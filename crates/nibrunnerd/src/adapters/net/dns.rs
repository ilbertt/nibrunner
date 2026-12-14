use std::collections::BTreeMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use guest_contract::instance_env::DNS_SERVERS;
use hickory_proto::op::{Edns, Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{DNSClass, RecordType};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

const DNS_PORT: u16 = 53;
const MAX_QUERY: usize = 4096;
const MAX_UDP_RESPONSE: usize = 1232;
const MAX_TASKS: usize = 128;
const QUERIES_PER_SECOND: u8 = 32;
const TCP_PER_GUEST: usize = 8;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

struct Budget {
    window: Instant,
    queries: u8,
    connections: Arc<Semaphore>,
}

#[derive(Default)]
struct Guests(Mutex<BTreeMap<Ipv4Addr, Budget>>);

impl Guests {
    fn admit<T>(&self, peer: SocketAddr, check: impl FnOnce(&mut Budget, Instant) -> T) -> Option<T> {
        let IpAddr::V4(ip) = peer.ip() else {
            return None;
        };
        if !matches!(ip.octets(), [10, 201, _, last] if last % 4 == 2) {
            return None;
        }
        let now = Instant::now();
        let mut guests = self.0.lock().ok()?;
        let budget = guests.entry(ip).or_insert_with(|| Budget {
            window: now,
            queries: 0,
            connections: Arc::new(Semaphore::new(TCP_PER_GUEST)),
        });
        Some(check(budget, now))
    }

    fn query(&self, peer: SocketAddr) -> bool {
        self.admit(peer, |budget, now| {
            if now.duration_since(budget.window) >= Duration::from_secs(1) {
                budget.window = now;
                budget.queries = 0;
            }
            if budget.queries >= QUERIES_PER_SECOND {
                return false;
            }
            budget.queries += 1;
            true
        })
        .unwrap_or(false)
    }

    fn connection(&self, peer: SocketAddr) -> Option<OwnedSemaphorePermit> {
        self.admit(peer, |budget, _| {
            budget.connections.clone().try_acquire_owned().ok()
        })
        .flatten()
    }
}

pub(crate) struct Relay(JoinHandle<()>);

impl Relay {
    pub(crate) async fn start() -> io::Result<Self> {
        let upstreams = DNS_SERVERS.map(|ip| {
            SocketAddr::V4(SocketAddrV4::new(
                ip.parse().expect("guest nameservers are IPv4 literals"),
                DNS_PORT,
            ))
        });
        let tcp = TcpListener::bind(nft_render::GUEST_DNS_RELAY).await?;
        let udp = UdpSocket::bind(nft_render::GUEST_DNS_RELAY).await?;
        Ok(Self(tokio::spawn(serve(tcp, Arc::new(udp), upstreams))))
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve(tcp: TcpListener, udp: Arc<UdpSocket>, upstreams: [SocketAddr; 2]) {
    let guests = Arc::new(Guests::default());
    let mut udp_jobs = JoinSet::new();
    let mut tcp_jobs = JoinSet::new();
    let mut datagram = [0; MAX_QUERY + 1];
    loop {
        tokio::select! {
            _ = udp_jobs.join_next(), if !udp_jobs.is_empty() => {}
            _ = tcp_jobs.join_next(), if !tcp_jobs.is_empty() => {}
            received = udp.recv_from(&mut datagram) => {
                let Ok((len, peer)) = received else { continue };
                if len > MAX_QUERY || udp_jobs.len() >= MAX_TASKS || !guests.query(peer) {
                    continue;
                }
                let packet = datagram[..len].to_vec();
                let udp = udp.clone();
                udp_jobs.spawn(async move {
                    if let Some(reply) = response(&packet, &upstreams, true).await {
                        let _result = udp.send_to(&reply, peer).await;
                    }
                });
            }
            accepted = tcp.accept() => {
                let Ok((stream, peer)) = accepted else { continue };
                if tcp_jobs.len() >= MAX_TASKS {
                    continue;
                }
                if let Some(permit) = guests.connection(peer) {
                    let guests = guests.clone();
                    tcp_jobs.spawn(async move {
                        let _permit = permit;
                        let _result = serve_tcp(stream, peer, &guests, &upstreams).await;
                    });
                }
            }
        }
    }
}

async fn serve_tcp(
    mut stream: TcpStream,
    peer: SocketAddr,
    guests: &Guests,
    upstreams: &[SocketAddr],
) -> io::Result<()> {
    loop {
        let packet = timeout(CLIENT_TIMEOUT, read_frame(&mut stream, MAX_QUERY)).await??;
        if !guests.query(peer) {
            return Ok(());
        }
        let Some(reply) = response(&packet, upstreams, false).await else {
            return Ok(());
        };
        timeout(CLIENT_TIMEOUT, write_frame(&mut stream, &reply)).await??;
    }
}

async fn read_frame(stream: &mut TcpStream, max: usize) -> io::Result<Vec<u8>> {
    let len = usize::from(stream.read_u16().await?);
    if !(12..=max).contains(&len) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid DNS frame length",
        ));
    }
    let mut packet = vec![0; len];
    stream.read_exact(&mut packet).await?;
    Ok(packet)
}

async fn write_frame(stream: &mut TcpStream, packet: &[u8]) -> io::Result<()> {
    let len = u16::try_from(packet.len()).map_err(io::Error::other)?;
    stream.write_u16(len).await?;
    stream.write_all(packet).await
}

fn request(packet: &[u8]) -> Option<(Message, Message)> {
    // Bound the section counts before decoding; clients can ask only a single ordinary question.
    let header = packet.get(..12)?;
    if header[4..10] != [0, 1, 0, 0, 0, 0] || u16::from_be_bytes([header[10], header[11]]) > 1 {
        return None;
    }
    let client = Message::from_vec(packet).ok()?;
    let question = client.queries.first()?;
    if client.metadata.message_type != MessageType::Query
        || client.metadata.op_code != OpCode::Query
        || question.query_class() != DNSClass::IN
        || matches!(question.query_type(), RecordType::AXFR | RecordType::IXFR)
        || client.signature.is_some()
        || !client.additionals.is_empty()
    {
        return None;
    }

    // Rebuild rather than relay arbitrary payloads, and never send guest-supplied EDNS options.
    let mut upstream = Message::query();
    upstream.add_query(question.clone());
    upstream.metadata.recursion_desired = true;
    upstream.metadata.checking_disabled = client.metadata.checking_disabled;
    if let Some(edns) = &client.edns {
        let mut clean = Edns::new();
        clean.set_dnssec_ok(edns.flags().dnssec_ok);
        upstream.set_edns(clean);
    }
    Some((client, upstream))
}

async fn exchange(server: SocketAddr, packet: &[u8], upstream: &Message) -> Option<Message> {
    let mut stream = TcpStream::connect(server).await.ok()?;
    write_frame(&mut stream, packet).await.ok()?;
    let bytes = read_frame(&mut stream, usize::from(u16::MAX)).await.ok()?;
    let reply = Message::from_vec(&bytes).ok()?;
    (reply.metadata.id == upstream.metadata.id
        && reply.metadata.message_type == MessageType::Response
        && reply.metadata.op_code == OpCode::Query
        && reply.queries == upstream.queries
        && reply.metadata.response_code != ResponseCode::ServFail)
        .then_some(reply)
}

async fn response(packet: &[u8], upstreams: &[SocketAddr], udp: bool) -> Option<Vec<u8>> {
    let (client, upstream) = request(packet)?;
    let request_wire = upstream.to_vec().ok()?;
    for server in upstreams {
        if let Ok(Some(mut reply)) =
            timeout(UPSTREAM_TIMEOUT, exchange(*server, &request_wire, &upstream)).await
        {
            reply.metadata.id = client.metadata.id;
            let wire = reply.to_vec().ok()?;
            if udp && wire.len() > usize::from(client.max_payload()).min(MAX_UDP_RESPONSE) {
                return reply.truncate().to_vec().ok();
            }
            return Some(wire);
        }
    }
    let mut failure = Message::error_msg(client.metadata.id, OpCode::Query, ResponseCode::ServFail);
    failure.add_queries(client.queries);
    failure.to_vec().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::op::Query;
    use hickory_proto::rr::{rdata::TXT, Name, RData, Record};

    fn query() -> Message {
        let mut query = Message::new(45, MessageType::Query, OpCode::Query);
        query.add_query(Query::query(
            Name::from_ascii("guest.example.").unwrap(),
            RecordType::TXT,
        ));
        query
    }

    #[tokio::test]
    async fn a_large_tcp_upstream_answer_is_truncated_for_udp_but_complete_for_tcp() {
        let stub = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstreams = [stub.local_addr().unwrap()];
        let server = async {
            for _ in 0..2 {
                let (mut connection, _) = stub.accept().await.unwrap();
                let request =
                    Message::from_vec(&read_frame(&mut connection, MAX_QUERY).await.unwrap()).unwrap();
                let question = &request.queries[0];
                assert_eq!(question.name().to_ascii(), "guest.example.");
                let payload = TXT::try_new((0..4).map(|_| vec![b'x'; 200])).unwrap();
                let mut reply = Message::response(request.metadata.id, OpCode::Query);
                reply.add_query(question.clone());
                reply.add_answer(Record::from_rdata(
                    question.name().clone(),
                    60,
                    RData::TXT(payload),
                ));
                write_frame(&mut connection, &reply.to_vec().unwrap())
                    .await
                    .unwrap();
            }
        };
        let client = async {
            let packet = query().to_vec().unwrap();
            for udp in [true, false] {
                let wire = response(&packet, &upstreams, udp).await.unwrap();
                let reply = Message::from_vec(&wire).unwrap();
                assert_eq!(reply.metadata.id, 45);
                assert_eq!(reply.queries, query().queries);
                assert_eq!(reply.metadata.truncation, udp);
                assert_eq!(reply.answers.len(), usize::from(!udp));
            }
        };
        timeout(Duration::from_secs(5), async { tokio::join!(server, client) })
            .await
            .unwrap();
    }

    #[test]
    fn dns_messages_other_than_single_public_queries_are_not_forwarded() {
        let mut transfer = query();
        transfer.queries[0].set_query_type(RecordType::AXFR);
        let mut private = query();
        private.queries[0].set_query_class(DNSClass::CH);
        let mut multiple = query();
        multiple.add_query(query().queries.remove(0));
        for invalid in [transfer, private, multiple, query().into_response()] {
            assert!(request(&invalid.to_vec().unwrap()).is_none());
        }
    }
}
