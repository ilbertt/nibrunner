use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use protocol::{AppId, DesiredInstance, HostDesiredState, Sha256Digest};

use crate::json_store::{parse_json, read_bytes, StoreError};

pub const WATCH_BACKSTOP: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub enum DesiredStateError {
    #[error("{0}")]
    Unreadable(#[from] StoreError),
    #[error("{path} holds a document this host cannot read: {reason}")]
    Malformed { path: String, reason: String },
}

impl DesiredStateError {
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// A document as this host read it: what it asks for, and the digest of the bytes it came from.
///
/// The digest is the file's own — what `sha256sum` says of it, not of anything this host renders
/// — so a control plane checks the report against the write it made rather than against a
/// rendering of it that whitespace or key order could move.
#[derive(Debug, Clone, PartialEq)]
pub struct AcceptedDocument {
    pub desired: HostDesiredState,
    pub digest: Sha256Digest,
}

pub fn read_desired_state(path: &Path) -> Result<Option<AcceptedDocument>, DesiredStateError> {
    let Some(bytes) = read_bytes(path)? else {
        return Ok(None);
    };
    let Some(value) = parse_json::<serde_json::Value>(path, &bytes)? else {
        return Ok(None);
    };
    let desired: HostDesiredState =
        serde_json::from_value(value).map_err(|error| DesiredStateError::Malformed {
            path: path.display().to_string(),
            reason: error.to_string(),
        })?;
    for instance in &desired.instances {
        crate::adapters::proxy::router::validate_access(&instance.access).map_err(|error| {
            DesiredStateError::Malformed {
                path: path.display().to_string(),
                reason: format!("{}: {error}", instance.app_id),
            }
        })?;
    }
    Ok(Some(AcceptedDocument {
        desired,
        digest: digest_of(&bytes),
    }))
}

/// What a document is known by, taken over the bytes it was read from.
pub fn digest_of(bytes: &[u8]) -> Sha256Digest {
    Sha256Digest::parse(hex::encode(<sha2::Sha256 as sha2::Digest>::digest(bytes)))
        .expect("a sha-256 renders as the lowercase hex a digest is")
}

/// What a document asks for that the one before it did not: the apps whose deployment or
/// desired state moved, or that are new, and the apps it no longer names. Everything else about
/// an instance is taken up without starting anything, so is not a change to converge on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    pub wanted: Vec<DesiredInstance>,
    pub gone: Vec<AppId>,
}

#[derive(Debug)]
pub struct DesiredStateCache {
    latest: Option<HostDesiredState>,
    activation_gates: BTreeMap<protocol::ActivationGroupId, Arc<tokio::sync::Mutex<()>>>,
    changed: tokio::sync::watch::Sender<u64>,
}

impl Default for DesiredStateCache {
    fn default() -> Self {
        Self {
            latest: None,
            activation_gates: BTreeMap::new(),
            changed: tokio::sync::watch::channel(0).0,
        }
    }
}

impl DesiredStateCache {
    pub(crate) fn activation_gate(
        &mut self,
        id: &protocol::ActivationGroupId,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.activation_gates.entry(id.clone()).or_default().clone()
    }

    pub fn watch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.changed.subscribe()
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn latest(&self) -> Option<&HostDesiredState> {
        self.latest.as_ref()
    }

    pub fn changes_in(&self, next: &HostDesiredState) -> Changes {
        let before: Vec<&DesiredInstance> = self
            .latest
            .as_ref()
            .map(|latest| latest.instances.iter().collect())
            .unwrap_or_default();
        let same_ask = |wanted: &DesiredInstance| {
            before.iter().any(|held| {
                held.app_id == wanted.app_id
                    && held.deployment_id == wanted.deployment_id
                    && held.desired_state == wanted.desired_state
            })
        };
        Changes {
            wanted: next
                .instances
                .iter()
                .filter(|wanted| !same_ask(wanted))
                .cloned()
                .collect(),
            gone: before
                .iter()
                .filter(|held| !next.instances.iter().any(|wanted| wanted.app_id == held.app_id))
                .map(|held| held.app_id.clone())
                .collect(),
        }
    }

    pub fn accept(&mut self, state: HostDesiredState) -> bool {
        let moved = !self
            .latest
            .as_ref()
            .is_some_and(|held| asks_the_same(held, &state));
        self.latest = Some(state);
        if moved {
            self.activation_gates.clear();
            self.changed.send_modify(|revision| *revision += 1);
        }
        moved
    }
}

/// Whether two documents ask for the same thing. `revision` is the control plane's own name for
/// its document and means nothing to this host, so one that renamed itself and changed nothing
/// else is not worth a pass — the report carries the new name either way.
fn asks_the_same(held: &HostDesiredState, next: &HostDesiredState) -> bool {
    *held
        == HostDesiredState {
            revision: held.revision.clone(),
            ..next.clone()
        }
}

pub struct DesiredStateWatch {
    directory: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    filename: std::ffi::OsString,
    #[cfg(target_os = "linux")]
    inotify: Option<nix::sys::inotify::Inotify>,
}

impl DesiredStateWatch {
    pub fn on(path: &Path) -> Self {
        let directory = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let _ = crate::json_store::make_directory(&directory, 0o700);
        Self {
            #[cfg(target_os = "linux")]
            inotify: linux::watch(&directory),
            filename: path.file_name().unwrap_or_default().to_os_string(),
            directory,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub async fn changed(&self) {
        #[cfg(target_os = "linux")]
        if let Some(inotify) = &self.inotify {
            let deadline = tokio::time::Instant::now() + WATCH_BACKSTOP;
            loop {
                match linux::wait_for(inotify, &self.filename, deadline).await {
                    linux::Settled::Named => return,
                    linux::Settled::RanOut => return,
                    linux::Settled::SomethingElse => continue,
                }
            }
        }
        tokio::time::sleep(WATCH_BACKSTOP).await;
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsStr;
    use std::os::fd::{AsFd, AsRawFd};

    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

    const WATCHED: AddWatchFlags = AddWatchFlags::IN_CLOSE_WRITE
        .union(AddWatchFlags::IN_MOVED_TO)
        .union(AddWatchFlags::IN_CREATE)
        .union(AddWatchFlags::IN_DELETE)
        .union(AddWatchFlags::IN_MOVED_FROM);

    pub(super) enum Settled {
        Named,
        SomethingElse,
        RanOut,
    }

    pub(super) fn watch(directory: &std::path::Path) -> Option<Inotify> {
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC).ok()?;
        inotify.add_watch(directory, WATCHED).ok()?;
        Some(inotify)
    }

    pub(super) async fn wait_for(
        inotify: &Inotify,
        filename: &OsStr,
        deadline: tokio::time::Instant,
    ) -> Settled {
        let raw = inotify.as_fd().as_raw_fd();
        let Ok(async_fd) =
            tokio::io::unix::AsyncFd::with_interest(RawDescriptor(raw), tokio::io::Interest::READABLE)
        else {
            return Settled::RanOut;
        };
        let Ok(Ok(mut ready)) = tokio::time::timeout_at(deadline, async_fd.readable()).await else {
            return Settled::RanOut;
        };
        let mut named = false;
        while let Ok(events) = inotify.read_events() {
            if events.is_empty() {
                break;
            }
            named |= events.iter().any(|event| event.name.as_deref() == Some(filename));
        }
        ready.clear_ready();
        if named {
            Settled::Named
        } else {
            Settled::SomethingElse
        }
    }

    struct RawDescriptor(std::os::fd::RawFd);

    impl AsRawFd for RawDescriptor {
        fn as_raw_fd(&self) -> std::os::fd::RawFd {
            self.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{desired_instance, desired_state, write_desired_state};
    use protocol::AccessPolicy;

    #[test]
    fn a_file_that_is_not_there_yet_is_the_ordinary_state_of_a_fresh_host() {
        let directory = tempfile::tempdir().unwrap();
        assert!(read_desired_state(&directory.path().join("desired.json"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn a_document_round_trips_and_one_that_is_not_a_document_says_so() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        let state = desired_state(|state| state.instances = vec![desired_instance(|_| {})]);
        write_desired_state(&path, &state);
        assert_eq!(
            read_desired_state(&path).unwrap().map(|read| read.desired),
            Some(state)
        );
        std::fs::write(&path, r#"{"hostId":"host-1"}"#).unwrap();
        assert!(read_desired_state(&path)
            .unwrap_err()
            .message()
            .contains("cannot read"));
    }

    #[test]
    fn what_changed_is_the_ask_for_each_app_and_not_the_rest_of_its_document() {
        let mut cache = DesiredStateCache::new();
        let first = desired_state(|state| state.instances = vec![desired_instance(|_| {})]);
        assert_eq!(
            cache.changes_in(&first),
            Changes {
                wanted: first.instances.clone(),
                gone: vec![]
            },
            "to a host that has seen nothing, every app is new"
        );
        cache.accept(first.clone());

        let renamed = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| {
                instance.hostnames = vec![crate::test_support::app_hostname()];
                instance.config.health_check.probe_mut().unwrap().interval_ms = 1;
            })]
        });
        assert_eq!(cache.changes_in(&renamed), Changes::default());

        let redeployed = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| {
                instance.deployment_id = protocol::DeploymentId::parse("dep-2").unwrap();
            })]
        });
        assert_eq!(cache.changes_in(&redeployed).wanted, redeployed.instances);

        let stopped = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| {
                instance.desired_state = protocol::DesiredInstanceState::Stopped;
            })]
        });
        assert_eq!(cache.changes_in(&stopped).wanted, stopped.instances);

        let other = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| {
                instance.app_id = protocol::AppId::parse("app-2").unwrap();
            })]
        });
        let changes = cache.changes_in(&other);
        assert_eq!(changes.wanted, other.instances);
        assert_eq!(changes.gone, vec![crate::test_support::app_id()]);
    }

    #[test]
    fn only_a_document_that_moved_is_worth_converging_on() {
        let mut cache = DesiredStateCache::new();
        let state = desired_state(|_| {});
        assert!(cache.accept(state.clone()));
        assert!(!cache.accept(state));
        assert!(cache.accept(desired_state(
            |state| state.instances = vec![desired_instance(|_| {})]
        )));
        assert_eq!(cache.latest().map(|state| state.instances.len()), Some(1));
    }

    #[test]
    fn a_policy_update_triggers_reconciliation_without_redeploying_the_app() {
        let mut cache = DesiredStateCache::new();
        let mut desired = desired_state(|state| state.instances = vec![desired_instance(|_| {})]);
        cache.accept(desired.clone());
        desired.instances[0].access = AccessPolicy::Jwt(crate::test_support::jwt::ed25519_policy());
        assert_eq!(cache.changes_in(&desired), Changes::default());
        assert!(cache.accept(desired));
    }

    #[test]
    fn basic_access_requires_a_valid_username_and_bounded_bcrypt_hash_without_logging_either() {
        use crate::test_support::basic::{policy, FIRST};
        use protocol::SecretString;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        let mut desired = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| instance.access = policy(FIRST))];
        });
        write_desired_state(&path, &desired);
        assert_eq!(read_desired_state(&path).unwrap().unwrap().desired, desired);
        let debug = format!("{:?}", desired.instances[0].access);
        assert!(!debug.contains(FIRST) && !debug.contains("alice"));

        for username in ["", " ", "name:part", "user\n", &"a".repeat(256)] {
            desired.instances[0].access = AccessPolicy::Basic(protocol::BasicAccessPolicy {
                username: SecretString::parse(username).unwrap(),
                password_hash: SecretString::parse(FIRST).unwrap(),
            });
            write_desired_state(&path, &desired);
            assert!(read_desired_state(&path)
                .unwrap_err()
                .message()
                .contains("username"));
        }
        for hash in [
            "plaintext".to_owned(),
            FIRST.replace("$10$", "$09$"),
            FIRST.replace("$10$", "$31$"),
            FIRST.replace("$2y$", "$2x$"),
            FIRST.replace('.', "!"),
        ] {
            desired.instances[0].access = policy(&hash);
            write_desired_state(&path, &desired);
            let error = read_desired_state(&path).unwrap_err().message();
            assert!(
                error.contains("app-1") && error.contains("passwordHash"),
                "{error}"
            );
            assert!(!error.contains(&hash) && !error.contains("alice"));
        }
    }

    #[test]
    fn a_malformed_jwt_policy_refuses_the_document_before_it_can_be_accepted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        let mut desired = desired_state(|state| {
            state.instances = vec![desired_instance(|instance| {
                instance.access = AccessPolicy::Jwt(crate::test_support::jwt::ed25519_policy());
            })];
        });
        write_desired_state(&path, &desired);
        assert_eq!(read_desired_state(&path).unwrap().unwrap().desired, desired);
        let mut invalid_policy = crate::test_support::jwt::ed25519_policy();
        invalid_policy.public_keys = protocol::JwtPublicKeys::Pem(vec!["invalid".to_string()]);
        desired.instances[0].access = AccessPolicy::Jwt(invalid_policy);
        write_desired_state(&path, &desired);
        let error = read_desired_state(&path).unwrap_err().message();
        assert!(error.contains("app-1"), "{error}");
        assert!(error.contains("public key"), "{error}");
    }

    #[test]
    fn only_a_changed_ask_notifies_the_scheduler() {
        let mut cache = DesiredStateCache::new();
        let mut changes = cache.watch();
        let first = desired_state(|_| {});
        cache.accept(first.clone());
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        cache.accept(first.clone());
        assert!(!changes.has_changed().unwrap());
        cache.accept(HostDesiredState {
            revision: protocol::Revision::parse("renamed").unwrap(),
            ..first
        });
        assert!(!changes.has_changed().unwrap());
        cache.accept(desired_state(|state| {
            state.instances = vec![desired_instance(|_| {})]
        }));
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn a_document_is_known_by_the_digest_of_the_file_it_was_read_from() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        write_desired_state(&path, &desired_state(|_| {}));

        let read = read_desired_state(&path)
            .unwrap()
            .expect("a document was written");
        assert_eq!(read.digest, digest_of(&std::fs::read(&path).unwrap()));

        // Whitespace the document does not carry still moves the file, and so the digest.
        let spaced = format!("  {}  ", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &spaced).unwrap();
        let spaced = read_desired_state(&path)
            .unwrap()
            .expect("a document was written");
        assert_eq!(spaced.desired, read.desired);
        assert_ne!(spaced.digest, read.digest);
    }

    #[test]
    fn a_file_that_is_not_json_at_all_is_told_apart_from_one_that_is_the_wrong_document() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        std::fs::write(&path, "}{").unwrap();
        let error = read_desired_state(&path).unwrap_err();
        assert!(matches!(error, DesiredStateError::Unreadable(_)), "{error}");
        assert!(error.message().contains("does not hold the JSON"));

        std::fs::write(&path, r#"{"hostId":"host-1","volumes":[]}"#).unwrap();
        let error = read_desired_state(&path).unwrap_err();
        assert!(matches!(error, DesiredStateError::Malformed { .. }), "{error}");
        assert!(error.message().contains("desired.json"), "{error}");
    }

    #[test]
    fn a_cache_that_has_taken_nothing_in_yet_has_nothing_to_converge_on() {
        let cache = DesiredStateCache::new();
        assert!(cache.latest().is_none());
        assert!(DesiredStateCache::default().latest().is_none());
    }

    #[test]
    fn a_document_that_moved_back_to_what_it_was_is_still_a_change_to_converge_on() {
        let mut cache = DesiredStateCache::new();
        let empty = desired_state(|_| {});
        let one = desired_state(|state| state.instances = vec![desired_instance(|_| {})]);
        assert!(cache.accept(empty.clone()));
        assert!(cache.accept(one));
        assert!(cache.accept(empty.clone()));
        assert_eq!(cache.latest(), Some(&empty));
    }

    #[test]
    fn a_document_that_only_renamed_itself_is_not_one_to_converge_on() {
        let mut cache = DesiredStateCache::new();
        let named = |revision: &str| {
            desired_state(|state| {
                state.revision = protocol::Revision::parse(revision).unwrap();
                state.instances = vec![desired_instance(|_| {})];
            })
        };
        assert!(cache.accept(named("deploy-1")));
        assert!(!cache.accept(named("deploy-2")));
        assert_eq!(
            cache.latest().map(|held| held.revision.clone()),
            Some(protocol::Revision::parse("deploy-2").unwrap()),
            "the name it goes by moved even though what it asks for did not"
        );

        let moved = desired_state(|state| {
            state.revision = protocol::Revision::parse("deploy-2").unwrap();
        });
        assert!(cache.accept(moved));
    }

    #[test]
    fn a_watch_makes_the_directory_it_is_asked_to_watch() {
        let directory = tempfile::tempdir().unwrap();
        let nested = directory.path().join("state");
        let watch = DesiredStateWatch::on(&nested.join("desired.json"));
        assert_eq!(watch.directory(), nested);
        assert!(nested.is_dir());
    }

    #[test]
    fn a_path_with_no_parent_at_all_is_watched_where_this_host_stands() {
        assert_eq!(DesiredStateWatch::on(Path::new("/")).directory(), Path::new("."));
    }

    #[tokio::test]
    async fn a_watch_settles_when_the_document_is_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        let watch = DesiredStateWatch::on(&path);
        let writer = tokio::spawn({
            let path = path.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                write_desired_state(&path, &desired_state(|_| {}));
            }
        });
        let settled = tokio::time::timeout(Duration::from_secs(5), watch.changed()).await;
        writer.await.unwrap();
        if cfg!(target_os = "linux") {
            assert!(settled.is_ok(), "the watch should have settled on the write");
        }
    }

    #[tokio::test]
    async fn a_write_to_something_else_in_the_directory_does_not_settle_the_watch() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desired.json");
        write_desired_state(&path, &desired_state(|_| {}));
        let watch = DesiredStateWatch::on(&path);

        let writer = tokio::spawn({
            let sibling = directory.path().join("reported.json");
            async move {
                for _ in 0..5 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    crate::json_store::write_json(&sibling, &serde_json::json!({ "a": 1 })).unwrap();
                }
            }
        });
        let settled = tokio::time::timeout(Duration::from_millis(400), watch.changed()).await;
        writer.await.unwrap();
        assert!(settled.is_err(), "a sibling moving is not the document moving");
    }
}
