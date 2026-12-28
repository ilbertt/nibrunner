use std::collections::{btree_map::Entry, BTreeMap};
use std::sync::{Arc, Mutex, MutexGuard};

use protocol::{AppId, DeploymentId};
use tokio::sync::watch;

use crate::domain::metrics::proxy::{OpenRequest, ProxyMetrics};

use super::router::Route;

#[derive(Default)]
struct AppActivity {
    deployment: Option<DeploymentId>,
    requests: usize,
    last_completed_request_ms: Option<i64>,
    suspension: Option<watch::Sender<()>>,
}

impl AppActivity {
    fn set_deployment(&mut self, deployment: Option<&DeploymentId>) {
        if self.deployment.as_ref() != deployment {
            self.deployment = deployment.cloned();
            self.last_completed_request_ms = None;
        }
    }

    fn keep(&self) -> bool {
        self.deployment.is_some() || self.requests != 0 || self.suspension.is_some()
    }
}

#[derive(Clone, Default)]
pub(super) struct Activity {
    apps: Arc<Mutex<BTreeMap<AppId, AppActivity>>>,
}

pub(super) enum Admission {
    Admitted(RequestActivity, OpenRequest),
    Suspended(watch::Receiver<()>),
}

impl Activity {
    fn apps(&self) -> MutexGuard<'_, BTreeMap<AppId, AppActivity>> {
        self.apps.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(super) fn admit(&self, route: &Route, metrics: &ProxyMetrics) -> Admission {
        let mut apps = self.apps();
        let activity = apps.entry(route.app_id.clone()).or_default();
        if let Some(suspension) = &activity.suspension {
            return Admission::Suspended(suspension.subscribe());
        }
        activity.set_deployment(Some(&route.deployment_id));
        activity.requests += 1;
        Admission::Admitted(
            RequestActivity {
                activity: self.clone(),
                app_id: route.app_id.clone(),
                deployment: route.deployment_id.clone(),
            },
            metrics.open(&route.app_id),
        )
    }

    pub(super) fn prepare_suspension(&self, app_id: &AppId) -> Option<RouterSuspensionLease> {
        let mut apps = self.apps();
        let activity = apps.entry(app_id.clone()).or_default();
        if activity.requests != 0 || activity.suspension.is_some() {
            return None;
        }
        activity.suspension = Some(watch::Sender::new(()));
        Some(RouterSuspensionLease {
            activity: self.clone(),
            app_id: app_id.clone(),
            last_completed_request_ms: activity.last_completed_request_ms,
        })
    }

    pub(super) fn keep_routes(&self, deployments: &BTreeMap<&AppId, &DeploymentId>) {
        self.apps().retain(|app_id, activity| {
            activity.set_deployment(deployments.get(app_id).copied());
            activity.keep()
        });
    }

    pub(super) fn forget_route(&self, app_id: &AppId) {
        self.update(app_id, |activity| activity.set_deployment(None));
    }

    fn update(&self, app_id: &AppId, update: impl FnOnce(&mut AppActivity)) {
        if let Entry::Occupied(mut entry) = self.apps().entry(app_id.clone()) {
            update(entry.get_mut());
            if !entry.get().keep() {
                entry.remove();
            }
        }
    }
}

pub(super) struct RequestActivity {
    activity: Activity,
    app_id: AppId,
    deployment: DeploymentId,
}

impl Drop for RequestActivity {
    fn drop(&mut self) {
        self.activity.update(&self.app_id, |activity| {
            activity.requests -= 1;
            if activity.deployment.as_ref() == Some(&self.deployment) {
                activity.last_completed_request_ms = Some(crate::clock::now_ms());
            }
        });
    }
}

#[must_use]
pub struct RouterSuspensionLease {
    activity: Activity,
    app_id: AppId,
    last_completed_request_ms: Option<i64>,
}

impl RouterSuspensionLease {
    pub fn last_completed_request_ms(&self) -> Option<i64> {
        self.last_completed_request_ms
    }
}

impl Drop for RouterSuspensionLease {
    fn drop(&mut self) {
        self.activity.update(&self.app_id, |activity| {
            activity.suspension = None;
        });
    }
}
