use std::fmt;
use std::num::NonZeroU16;

use thiserror::Error;

/// A normalized policy for TCP destination ports on forwarded guest egress.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeniedTcpEgressPorts(DeniedEgressPorts);

/// A normalized selection of destination ports for one transport on forwarded guest egress.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DeniedEgressPorts(PortSelection);

#[derive(Debug, Clone, PartialEq, Eq)]
enum PortSelection {
    All,
    Listed(Vec<PortSpan>),
}

impl Default for PortSelection {
    fn default() -> Self {
        Self::Listed(Vec::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PortSpan {
    first: NonZeroU16,
    last: NonZeroU16,
}

impl fmt::Display for PortSpan {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { first, last } = self;
        if first == last {
            write!(out, "{first}")
        } else {
            write!(out, "{first}-{last}")
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TcpEgressPortsError {
    #[error("the TCP egress port wildcard \"*\" must be the only entry")]
    WildcardMustBeAlone,
    #[error("invalid TCP egress port entry {0:?}; expected a port or ascending range within 1..=65535")]
    InvalidEntry(String),
}

impl DeniedTcpEgressPorts {
    /// Parses decimal ports, inclusive `first-last` ranges, or a sole `*`. An empty list denies nothing.
    ///
    /// # Errors
    /// Rejects malformed ports or ranges, and a wildcard accompanied by any other entry.
    pub fn parse(entries: &[impl AsRef<str>]) -> Result<Self, TcpEgressPortsError> {
        DeniedEgressPorts::parse(entries)
            .map(Self)
            .map_err(|error| match error {
                EgressPortsError::WildcardMustBeAlone => TcpEgressPortsError::WildcardMustBeAlone,
                EgressPortsError::InvalidEntry(entry) => TcpEgressPortsError::InvalidEntry(entry),
            })
    }

    /// Returns the canonical config entries: a sole wildcard or sorted, disjoint port spans.
    pub fn to_entries(&self) -> Vec<String> {
        self.0.to_entries()
    }

    pub(crate) fn matches(&self) -> impl Iterator<Item = String> + '_ {
        self.0.matches("tcp")
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EgressPortsError {
    #[error("the egress port wildcard \"*\" must be the only entry")]
    WildcardMustBeAlone,
    #[error("invalid egress port entry {0:?}; expected a port or ascending range within 1..=65535")]
    InvalidEntry(String),
}

impl DeniedEgressPorts {
    /// Parses decimal ports, inclusive `first-last` ranges, or a sole `*`. An empty list denies nothing.
    ///
    /// # Errors
    /// Rejects malformed ports or ranges, and a wildcard accompanied by any other entry.
    pub fn parse(entries: &[impl AsRef<str>]) -> Result<Self, EgressPortsError> {
        if entries.iter().any(|entry| entry.as_ref() == "*") {
            return if entries.len() == 1 {
                Ok(Self(PortSelection::All))
            } else {
                Err(EgressPortsError::WildcardMustBeAlone)
            };
        }

        let mut spans = entries
            .iter()
            .map(|entry| {
                let entry = entry.as_ref();
                parse_span(entry).ok_or_else(|| EgressPortsError::InvalidEntry(entry.to_owned()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        spans.sort_unstable();
        let mut merged: Vec<PortSpan> = Vec::new();
        for span in spans {
            if let Some(previous) = merged.last_mut() {
                if span.first.get() <= previous.last.get().saturating_add(1) {
                    previous.last = previous.last.max(span.last);
                    continue;
                }
            }
            merged.push(span);
        }
        Ok(Self(PortSelection::Listed(merged)))
    }

    /// Returns the canonical config entries: a sole wildcard or sorted, disjoint port spans.
    pub fn to_entries(&self) -> Vec<String> {
        match &self.0 {
            PortSelection::All => vec!["*".to_owned()],
            PortSelection::Listed(spans) => spans.iter().map(ToString::to_string).collect(),
        }
    }

    pub(crate) fn matches(&self, transport: &'static str) -> impl Iterator<Item = String> + '_ {
        let (all, spans) = match &self.0 {
            PortSelection::All => (Some(format!("meta l4proto {transport}")), &[][..]),
            PortSelection::Listed(spans) => (None, spans.as_slice()),
        };
        all.into_iter()
            .chain(spans.iter().map(move |span| format!("{transport} dport {span}")))
    }
}

fn parse_span(entry: &str) -> Option<PortSpan> {
    fn port(raw: &str) -> Option<NonZeroU16> {
        if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        raw.parse().ok()
    }

    let (first, last) = entry.split_once('-').unwrap_or((entry, entry));
    let first = port(first)?;
    let last = port(last)?;
    (first <= last).then_some(PortSpan { first, last })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_port_lists_render_the_same_numeric_matches() {
        let inputs = ["65535", "045", "001-3", "2-4", "5", "45-45", "65534-65535"];
        let policy = DeniedTcpEgressPorts::parse(&inputs).unwrap();
        assert_eq!(
            policy,
            DeniedTcpEgressPorts::parse(&["1-5", "45", "65534-65535"]).unwrap()
        );
        assert_eq!(
            policy.matches().collect::<Vec<_>>(),
            ["tcp dport 1-5", "tcp dport 45", "tcp dport 65534-65535"]
        );
    }

    #[test]
    fn only_a_sole_wildcard_selects_all_tcp_and_an_empty_list_selects_nothing() {
        assert_eq!(
            DeniedTcpEgressPorts::parse(&["*"])
                .unwrap()
                .matches()
                .collect::<Vec<_>>(),
            ["meta l4proto tcp"]
        );
        let empty: [&str; 0] = [];
        assert_eq!(
            DeniedTcpEgressPorts::parse(&empty).unwrap(),
            DeniedTcpEgressPorts::default()
        );
        assert_eq!(DeniedTcpEgressPorts::default().matches().next(), None);
        for entries in [["*", "*"], ["25", "*"], ["*", "25"], ["*", ""]] {
            assert_eq!(
                DeniedTcpEgressPorts::parse(&entries),
                Err(TcpEgressPortsError::WildcardMustBeAlone)
            );
        }
    }

    #[test]
    fn malformed_ports_and_ranges_cannot_enter_the_ruleset() {
        for entry in [
            "",
            "0",
            "65536",
            "1-0",
            "1-65536",
            "9-8",
            "+25",
            "-25",
            "1-+2",
            "1--2",
            "1-",
            "1-2-3",
            " 25",
            "25 ",
            "1 - 2",
            "２５",
            "smtp",
            "25; accept",
        ] {
            assert_eq!(
                DeniedTcpEgressPorts::parse(&["80", entry]),
                Err(TcpEgressPortsError::InvalidEntry(entry.to_owned()))
            );
        }
    }
}
