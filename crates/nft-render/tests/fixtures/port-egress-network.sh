guest=port-egress-guest-$$
server=port-egress-server-$$
trap 'ip netns del "$guest"; ip netns del "$server"' EXIT
ip netns add "$guest"
ip netns add "$server"
ip link add nbr0 type veth peer name eth0 netns "$guest"
ip link add uplink type veth peer name eth0 netns "$server"
ip link set nbr0 address 02:00:00:00:00:01
ip -n "$guest" link set eth0 address 02:00:00:00:00:02
ip addr add 10.201.0.1/30 dev nbr0
ip addr add 2001:db8:1::1/64 dev nbr0 nodad
ip addr add 203.0.113.1/30 dev uplink
ip addr add 2001:db8:2::1/64 dev uplink nodad
ip link set nbr0 up
ip link set uplink up
ip -n "$guest" link set eth0 up
ip -n "$server" link set eth0 up
ip -n "$guest" addr add 10.201.0.2/30 dev eth0
ip -n "$guest" addr add 2001:db8:1::2/64 dev eth0 nodad
ip -n "$server" addr add 203.0.113.2/30 dev eth0
ip -n "$server" addr add 2001:db8:2::2/64 dev eth0 nodad
# The router's guest-input rule would reject IPv6 neighbour discovery.
ip -n "$guest" -6 neigh replace 2001:db8:1::1 lladdr 02:00:00:00:00:01 nud permanent dev eth0
ip -6 neigh replace 2001:db8:1::2 lladdr 02:00:00:00:00:02 nud permanent dev nbr0
ip -n "$guest" route add default via 10.201.0.1
ip -n "$guest" -6 route add default via 2001:db8:1::1
ip -n "$server" route add 10.201.0.0/30 via 203.0.113.1
ip -n "$server" -6 route add 2001:db8:1::/64 via 2001:db8:2::1
sysctl -qw net.ipv4.ip_forward=1 net.ipv6.conf.all.forwarding=1
