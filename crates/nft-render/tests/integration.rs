#![allow(clippy::unwrap_used)]

use std::collections::BTreeSet;
use std::process::Command;

use nft_render::egress::{egress_listing, egress_transaction, parse_egress, EgressBindings, EgressCounts};
use nft_render::{
    parse_kernel_ruleset, render_ruleset, DeniedEgressPorts, DeniedTcpEgressPorts, FirewallState,
    GUEST_DNS_RELAY,
};
use protocol::AppId;

#[test]
fn standard_dns_uses_the_host_relay_without_an_egress_policy() {
    check_dns_relay(&[]);
}

#[test]
fn dns_redirect_keeps_original_nameservers_reachable_without_opening_forwarded_udp() {
    check_dns_relay(&["*"]);
}

fn check_dns_relay(denied_ports: &[&str]) {
    if std::env::var("NIBRUNNER_INTEGRATION").as_deref() != Ok("1") {
        return;
    }
    let output = Command::new("unshare")
        .args([
            "--mount-proc",
            "-n",
            "sh",
            "-ec",
            concat!(
                include_str!("fixtures/port-egress-network.sh"),
                include_str!("fixtures/dns-relay.sh"),
            ),
        ])
        .env(
            "RULES",
            render_ruleset(&FirewallState {
                denied_udp_egress_ports: DeniedEgressPorts::parse(denied_ports).unwrap(),
                ..Default::default()
            }),
        )
        .env("DENY_ALL_UDP", if denied_ports == ["*"] { "1" } else { "0" })
        .env("RELAY", GUEST_DNS_RELAY.to_string())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let [echo, installed]: [String; 2] = serde_json::from_slice(&output.stdout).unwrap();
    let expected = parse_kernel_ruleset(&echo).expect("nft echoed both address families");
    assert_eq!(
        parse_kernel_ruleset(&installed).as_deref(),
        Some(expected.as_str())
    );
}

#[test]
fn tcp_egress_denies_existing_and_new_guest_flows_but_not_inbound_replies() {
    if std::env::var("NIBRUNNER_INTEGRATION").as_deref() != Ok("1") {
        return;
    }
    let rules = |entries: &[&str]| {
        render_ruleset(&FirewallState {
            denied_tcp_egress_ports: DeniedTcpEgressPorts::parse(entries).unwrap(),
            ..Default::default()
        })
    };
    let output = Command::new("unshare")
        .args([
            "--mount-proc",
            "-n",
            "sh",
            "-ec",
            concat!(
                include_str!("fixtures/port-egress-network.sh"),
                include_str!("fixtures/tcp-egress-traffic.sh"),
            ),
        ])
        .env("INITIAL", rules(&[]))
        .env("SELECTED", rules(&["08080", "8082-8084", "8083-8085"]))
        .env("ALL_TCP", rules(&["*"]))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let snapshots = std::str::from_utf8(&output.stdout).unwrap().lines();
    assert_eq!(
        snapshots.clone().count(),
        6,
        "three policies exercised for each IP family"
    );
    for snapshot in snapshots {
        let [echo, installed]: [String; 2] = serde_json::from_str(snapshot).unwrap();
        let expected = parse_kernel_ruleset(&echo).expect("nft echoed both address families");
        assert_eq!(
            parse_kernel_ruleset(&installed).as_deref(),
            Some(expected.as_str()),
            "nft's committed transaction and read-back must agree for HostFirewall"
        );
    }
}

#[test]
fn udp_egress_denies_new_and_existing_guest_flows_but_not_tcp_host_udp_or_inbound_replies() {
    if std::env::var("NIBRUNNER_INTEGRATION").as_deref() != Ok("1") {
        return;
    }
    let rules = |entries: &[&str]| {
        render_ruleset(&FirewallState {
            denied_udp_egress_ports: DeniedEgressPorts::parse(entries).unwrap(),
            ..Default::default()
        })
    };
    let output = Command::new("unshare")
        .args([
            "--mount-proc",
            "-n",
            "sh",
            "-ec",
            concat!(
                include_str!("fixtures/port-egress-network.sh"),
                include_str!("fixtures/udp-egress-traffic.sh"),
            ),
        ])
        .env("INITIAL", rules(&[]))
        .env("SELECTED", rules(&["8080", "8082-8084"]))
        .env("ALL_UDP", rules(&["*"]))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn normal_connections_and_refusals_follow_the_tap_lease_across_firewall_replacement_and_reuse() {
    if std::env::var("NIBRUNNER_INTEGRATION").as_deref() != Ok("1") {
        return;
    }
    let a = AppId::parse("first-app").unwrap();
    let b = AppId::parse("second-app").unwrap();
    let initial: EgressBindings = [(a.clone(), Some(0))].into();
    let reused: EgressBindings = [(a.clone(), None), (b.clone(), Some(0))].into();
    let apps: BTreeSet<_> = reused.keys().cloned().collect();
    let output = Command::new("unshare")
        .args([
            "--mount-proc",
            "-n",
            "sh",
            "-ec",
            include_str!("fixtures/egress-traffic.sh"),
        ])
        .env("ISOLATION", nft_render::render_ruleset(&Default::default()))
        .env("LISTING", egress_listing(&apps))
        .env("INITIAL", egress_transaction(None, &initial))
        .env("REUSED", egress_transaction(Some(&initial), &reused))
        .env(
            "DETACHED",
            egress_transaction(Some(&reused), &[(b.clone(), Some(0))].into()),
        )
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let counts = parse_egress(std::str::from_utf8(&output.stdout).unwrap(), &apps).unwrap();
    assert_eq!(
        counts[&a],
        EgressCounts {
            attempts: 5,
            passed: 3,
            destinations: 3,
            unrecorded: 0
        }
    );
    assert_eq!(
        counts[&b],
        EgressCounts {
            attempts: 1,
            passed: 1,
            destinations: 1,
            unrecorded: 0
        }
    );
}
