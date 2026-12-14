use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::process::Command;
use std::time::Duration;

use guest_contract::instance_env::DNS_SERVERS;
use hickory_proto::op::{Message, OpCode};
use hickory_proto::rr::{rdata::A, RData, Record, RecordType};
use nibrunnerd::test_support::egress::EgressEndpoint;
use protocol::InstanceState;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

struct TestResolver {
    table: String,
    task: JoinHandle<()>,
}

impl TestResolver {
    async fn start(answer: Ipv4Addr) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let table = format!("nibrunner_dns_test_{}", std::process::id());
        let [first, second] = DNS_SERVERS;
        // Only the relay's host-originated upstream leg is redirected. The guest still reaches
        // the production rules through its TAP, and this test never contacts public resolvers.
        let command = format!(
            "table ip {table} {{ chain output {{ type nat hook output priority -101; policy accept; \
             ip daddr {{ {first}, {second} }} tcp dport 53 redirect to :{port}; }}; }}"
        );
        let output = Command::new("nft").arg(command).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _result =
                    tokio::time::timeout(Duration::from_secs(2), respond(&mut stream, answer)).await;
            }
        });
        Self { table, task }
    }
}

impl Drop for TestResolver {
    fn drop(&mut self) {
        self.task.abort();
        let _result = Command::new("nft")
            .args(["delete", "table", "ip", &self.table])
            .output();
    }
}

async fn respond(stream: &mut TcpStream, answer: Ipv4Addr) -> std::io::Result<()> {
    let length = usize::from(stream.read_u16().await?);
    let mut buffer = vec![0; length];
    stream.read_exact(&mut buffer).await?;
    let request = Message::from_vec(&buffer).map_err(std::io::Error::other)?;
    let mut reply = Message::response(request.metadata.id, OpCode::Query);
    reply.metadata.recursion_available = true;
    for query in &request.queries {
        reply.add_query(query.clone());
        if query.query_type() == RecordType::A {
            reply.add_answer(Record::from_rdata(query.name().clone(), 0, RData::A(A(answer))));
        }
    }
    let wire = reply.to_vec().map_err(std::io::Error::other)?;
    stream.write_u16(u16::try_from(wire.len()).unwrap()).await?;
    stream.write_all(&wire).await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_guest_resolves_names_with_udp_blocked_before_and_after_snapshot_restore() {
    let Some(host) = crate::host_with(|config| {
        config.egress.dns_relay = true;
        config.egress.denied_udp_egress_ports = nft_render::DeniedEgressPorts::parse(&["*"]).unwrap();
    })
    .await
    else {
        return;
    };
    let endpoint = EgressEndpoint::start();
    let SocketAddr::V4(address) = endpoint.address() else {
        panic!("the egress test endpoint is IPv4");
    };
    let _resolver = TestResolver::start(*address.ip()).await;
    let app = host.tenant(1).on_request(60_000);
    host.deploy(std::slice::from_ref(&app)).await;
    host.until_state(&app.app_id, InstanceState::Running).await;
    host.until_routed(&app).await;

    assert_dns(&host, &app, address, "cold-guest.example.").await;
    assert_eq!(host.get(&app, "/remember").await.unwrap().body, "1");
    host.let_sleep(&app).await;
    assert_dns(&host, &app, address, "restored-guest.example.").await;
    assert_eq!(host.get(&app, "/remember").await.unwrap().body, "2");
    host.stop().await;
}

async fn assert_dns(
    host: &crate::RunningHost,
    app: &nibrunnerd::test_support::machine::Tenant,
    address: SocketAddrV4,
    name: &str,
) {
    let reply = host
        .get(app, &format!("/reach?addr={name}:{}", address.port()))
        .await
        .unwrap();
    assert!(reply.body.starts_with("reached"), "{name}: {}", reply.body);
}
