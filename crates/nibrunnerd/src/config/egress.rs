use std::net::{Ipv4Addr, Ipv6Addr};

use nft_render::{DeniedEgressPorts, DeniedTcpEgressPorts};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{required, ConfigError};

/// Extra destination ranges denied to guests, in addition to the firewall's built-in rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressConfig {
    pub dns_relay: bool,
    pub denied_addresses_v4: Vec<String>,
    pub denied_addresses_v6: Vec<String>,
    pub denied_tcp_egress_ports: DeniedTcpEgressPorts,
    pub denied_udp_egress_ports: DeniedEgressPorts,
}

const CIDR_V4: &str = r"^\s*[0-9]{1,3}(\.[0-9]{1,3}){3}/\+?0*([0-9]|[12][0-9]|3[0-2])\s*$";
const CIDR_V6: &str = r"^\s*[0-9A-Fa-f.]*:[0-9A-Fa-f:.]*/\+?0*([0-9]{1,2}|1[01][0-9]|12[0-8])\s*$";

/// Each IP family needs an explicit list, even if it is empty.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "network")]
#[schemars(extend("allOf" = [
    { "anyOf": [
        { "properties": { "egress": { "required": ["denied_addresses_v4"] } } },
        { "required": ["denied_egress_addresses_v4"] }
    ] },
    { "anyOf": [
        { "properties": { "egress": { "required": ["denied_addresses_v6"] } } },
        { "required": ["denied_egress_addresses_v6"] }
    ] }
]))]
pub(super) struct NetworkFile {
    egress: Option<EgressFile>,
    /// Relay DNS to the public nameservers already configured in guests, even when forwarded UDP is denied.
    #[serde(skip_serializing_if = "Option::is_none")]
    dns_relay: Option<bool>,
    /// Legacy source for `egress.denied_addresses_v4`; requires an `egress` table.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(inner(pattern(CIDR_V4)), extend("deprecated" = true))]
    denied_egress_addresses_v4: Option<Vec<String>>,
    /// Legacy source for `egress.denied_addresses_v6`; requires an `egress` table.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(inner(pattern(CIDR_V6)), extend("deprecated" = true))]
    denied_egress_addresses_v6: Option<Vec<String>>,
}

/// Additional guest destination denies. If also supplied under `network`, the lists must match.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "network.egress")]
struct EgressFile {
    /// IPv4 CIDRs with prefix lengths from 0 to 32. May be empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(inner(pattern(CIDR_V4)))]
    denied_addresses_v4: Option<Vec<String>>,
    /// IPv6 CIDRs with prefix lengths from 0 to 128. May be empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(inner(pattern(CIDR_V6)))]
    denied_addresses_v6: Option<Vec<String>>,
    /// Optional destination-port policy for forwarded guest TCP.
    #[serde(skip_serializing_if = "Option::is_none")]
    tcp: Option<TcpFile>,
    /// Optional destination-port policy for forwarded guest UDP.
    #[serde(skip_serializing_if = "Option::is_none")]
    udp: Option<UdpFile>,
}

const PORT_ENTRY: &str = concat!(
    r"^(?:\*|0*(?:[1-9][0-9]{0,3}|[1-5][0-9]{4}|6[0-4][0-9]{3}|65[0-4][0-9]{2}|655[0-2][0-9]|6553[0-5])",
    r"(?:-0*(?:[1-9][0-9]{0,3}|[1-5][0-9]{4}|6[0-4][0-9]{3}|65[0-4][0-9]{2}|655[0-2][0-9]|6553[0-5]))?)$"
);

macro_rules! port_file {
    ($name:ident, $schema:literal, $($description:literal),+) => {
        #[derive(Debug, Serialize, Deserialize, JsonSchema)]
        #[serde(deny_unknown_fields)]
        #[schemars(rename = $schema)]
        struct $name {
            $(#[doc = $description])+
            #[serde(skip_serializing_if = "Option::is_none")]
            #[schemars(
                inner(pattern(PORT_ENTRY)),
                extend("if" = { "contains": { "const": "*" } }, "then" = { "maxItems": 1 })
            )]
            denied_ports: Option<Vec<String>>,
        }
    };
}

port_file!(
    TcpFile,
    "network.egress.tcp",
    "Decimal port strings (1–65535), inclusive ascending ranges, or a sole `*` for all TCP.",
    "Omit the list or use an empty array for no additional TCP restrictions."
);
port_file!(
    UdpFile,
    "network.egress.udp",
    "Decimal port strings (1–65535), inclusive ascending ranges, or a sole `*` for all UDP.",
    "Omit the list or use an empty array for no additional UDP restrictions.",
    "With the DNS relay off, denying UDP port 53 interrupts guest DNS. Denying UDP port 443 can interrupt QUIC/HTTP/3."
);

impl NetworkFile {
    pub(super) fn parse(&self) -> Result<EgressConfig, ConfigError> {
        let egress = required("network.egress", self.egress.as_ref())?;
        Ok(EgressConfig {
            dns_relay: self.dns_relay.unwrap_or(false),
            denied_addresses_v4: Family::V4.resolve(
                egress.denied_addresses_v4.as_deref(),
                self.denied_egress_addresses_v4.as_deref(),
            )?,
            denied_addresses_v6: Family::V6.resolve(
                egress.denied_addresses_v6.as_deref(),
                self.denied_egress_addresses_v6.as_deref(),
            )?,
            denied_tcp_egress_ports: DeniedTcpEgressPorts::parse(
                egress
                    .tcp
                    .as_ref()
                    .and_then(|tcp| tcp.denied_ports.as_deref())
                    .unwrap_or_default(),
            )
            .map_err(|error| {
                ConfigError::invalid(
                    "network.egress.tcp.denied_ports",
                    format!("a valid TCP port list: {error}"),
                )
            })?,
            denied_udp_egress_ports: DeniedEgressPorts::parse(
                egress
                    .udp
                    .as_ref()
                    .and_then(|udp| udp.denied_ports.as_deref())
                    .unwrap_or_default(),
            )
            .map_err(|error| {
                ConfigError::invalid(
                    "network.egress.udp.denied_ports",
                    format!("a valid UDP port list: {error}"),
                )
            })?,
        })
    }

    pub(super) fn from_egress(egress: &EgressConfig) -> Self {
        Self {
            egress: Some(EgressFile {
                denied_addresses_v4: Some(egress.denied_addresses_v4.clone()),
                denied_addresses_v6: Some(egress.denied_addresses_v6.clone()),
                tcp: Some(TcpFile {
                    denied_ports: Some(egress.denied_tcp_egress_ports.to_entries()),
                }),
                udp: Some(UdpFile {
                    denied_ports: Some(egress.denied_udp_egress_ports.to_entries()),
                }),
            }),
            dns_relay: egress.dns_relay.then_some(true),
            denied_egress_addresses_v4: None,
            denied_egress_addresses_v6: None,
        }
    }
}

#[derive(Clone, Copy)]
enum Family {
    V4,
    V6,
}

impl Family {
    fn resolve(
        self,
        canonical: Option<&[String]>,
        legacy: Option<&[String]>,
    ) -> Result<Vec<String>, ConfigError> {
        let (field, old_field) = match self {
            Self::V4 => (
                "network.egress.denied_addresses_v4",
                "network.denied_egress_addresses_v4",
            ),
            Self::V6 => (
                "network.egress.denied_addresses_v6",
                "network.denied_egress_addresses_v6",
            ),
        };
        match (canonical, legacy) {
            (Some(current), Some(old)) => {
                let current = self.parse_cidrs(field, current)?;
                let old = self.parse_cidrs(old_field, old)?;
                if current != old {
                    return Err(ConfigError::invalid(
                        field,
                        format!("the same list as {old_field}; the two settings conflict"),
                    ));
                }
                Ok(current)
            }
            (None, Some(old)) => self.parse_cidrs(old_field, old),
            (current, None) => self.parse_cidrs(field, required(field, current)?),
        }
    }

    fn parse_cidrs(self, field: &str, values: &[String]) -> Result<Vec<String>, ConfigError> {
        values
            .iter()
            .map(|value| {
                let value = value.trim();
                let (address, length) = value.split_once('/').ok_or_else(|| {
                    ConfigError::invalid(field, format!("a CIDR range, but {value} has no prefix length"))
                })?;
                let bits: u8 = length.parse().map_err(|_| {
                    ConfigError::invalid(
                        field,
                        format!("a CIDR range, but {length} is not a prefix length"),
                    )
                })?;
                let (family, valid, widest) = match self {
                    Self::V4 => ("IPv4", address.parse::<Ipv4Addr>().is_ok(), 32),
                    Self::V6 => ("IPv6", address.parse::<Ipv6Addr>().is_ok(), 128),
                };
                if !valid {
                    return Err(ConfigError::invalid(
                        field,
                        format!("an {family} range, but {address} is not an {family} address"),
                    ));
                }
                if bits > widest {
                    return Err(ConfigError::invalid(
                        field,
                        format!("a range, and /{bits} is wider than the {widest} bits an address has"),
                    ));
                }
                Ok(value.to_string())
            })
            .collect()
    }
}
