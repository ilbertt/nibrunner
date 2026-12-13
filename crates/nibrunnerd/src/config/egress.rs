use std::net::{Ipv4Addr, Ipv6Addr};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{required, ConfigError};

/// Extra destination ranges denied to guests, in addition to the firewall's built-in rules.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgressConfig {
    pub denied_addresses_v4: Vec<String>,
    pub denied_addresses_v6: Vec<String>,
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
}

impl NetworkFile {
    pub(super) fn parse(&self) -> Result<EgressConfig, ConfigError> {
        let egress = required("network.egress", self.egress.as_ref())?;
        Ok(EgressConfig {
            denied_addresses_v4: Family::V4.resolve(
                egress.denied_addresses_v4.as_deref(),
                self.denied_egress_addresses_v4.as_deref(),
            )?,
            denied_addresses_v6: Family::V6.resolve(
                egress.denied_addresses_v6.as_deref(),
                self.denied_egress_addresses_v6.as_deref(),
            )?,
        })
    }

    pub(super) fn from_egress(egress: &EgressConfig) -> Self {
        Self {
            egress: Some(EgressFile {
                denied_addresses_v4: Some(egress.denied_addresses_v4.clone()),
                denied_addresses_v6: Some(egress.denied_addresses_v6.clone()),
            }),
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
