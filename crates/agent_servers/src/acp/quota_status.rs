use super::{ClientContext, map_acp_error};
use agent_client_protocol::{
    JsonRpcResponse, PreparedRequest, Protocol, v1::schema as v1, v2::schema as v2,
};
use anyhow::{Context as _, Result};
use collections::HashSet;
use futures::channel::oneshot;
use gpui::{App, AsyncApp, Task};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use util::ResultExt as _;

pub(super) struct ConnectionQuotaStatus {
    snapshots: RefCell<watch::Sender<Option<v2::QuotaStatusResponse>>>,
    generation: Cell<u64>,
    temporary_session_requests: RefCell<HashSet<v2::RequestId>>,
}

impl ConnectionQuotaStatus {
    pub(super) fn new() -> Rc<Self> {
        Rc::new(Self {
            snapshots: RefCell::new(watch::channel(None).0),
            generation: Cell::new(0),
            temporary_session_requests: RefCell::new(HashSet::default()),
        })
    }

    /// Nobody is there to answer what an agent asks while it creates a temporary session.
    /// Request IDs aren't reused, so they never have to be forgotten.
    pub(super) fn refuse_questions_from(&self, request_id: v2::RequestId) {
        self.temporary_session_requests
            .borrow_mut()
            .insert(request_id);
    }

    pub(super) fn refuses_questions_from(&self, request_id: &v2::RequestId) -> bool {
        self.temporary_session_requests
            .borrow()
            .contains(request_id)
    }

    pub(super) fn receiver(&self) -> watch::Receiver<Option<v2::QuotaStatusResponse>> {
        self.snapshots.borrow().receiver()
    }

    /// Resolves to the agent's own answer, even when a newer notification kept it from being
    /// published. A failure publishes nothing, so the last known quota stays.
    pub(super) fn query(
        self: &Rc<Self>,
        response: impl Future<Output = Result<v2::QuotaStatusResponse>> + 'static,
        cx: &App,
    ) -> Task<Result<v2::QuotaStatusResponse>> {
        let generation = self.generation.get();
        let status = Rc::downgrade(self);
        cx.foreground_executor().spawn(async move {
            let response = response.await?;
            if let Some(status) = status.upgrade()
                && status.generation.get() == generation
            {
                status.publish(response.clone());
            }
            Ok(response)
        })
    }

    fn publish(&self, snapshot: v2::QuotaStatusResponse) {
        // Even an identical notification is a newer observation than an outstanding query.
        self.generation.set(self.generation.get() + 1);
        // The latest value is retained even when nothing is watching.
        self.snapshots.borrow_mut().send(Some(snapshot)).ok();
    }
}

/// Runs `read` while the session that `request` creates is open.
pub(super) async fn read_in_temporary_session<Response: JsonRpcResponse + 'static, P: Protocol>(
    request: PreparedRequest<Response, P>,
    close: impl FnOnce(Response) + Send + 'static,
    read: impl FnOnce() -> Task<Result<v2::QuotaStatusResponse>>,
) -> Result<v2::QuotaStatusResponse> {
    let (created, creation) = oneshot::channel();
    let cancellation = request.cancellation_handle();
    request
        .on_receiving_result(
            async move |result: Result<Response, agent_client_protocol::Error>| {
                // The session closes wherever this guard is dropped, so also when the read was
                // abandoned before the agent answered.
                created
                    .send(result.map(|response| util::defer(move || close(response))))
                    .ok();
                Ok(())
            },
        )
        .map_err(map_acp_error)?;
    let _cancel_when_abandoned = util::defer(move || {
        cancellation.cancel().log_err();
    });
    let _session = creation
        .await
        .context("The agent didn't create a temporary session")?
        .map_err(map_acp_error)?;
    read().await
}

pub(super) fn from_v1(pools: Vec<v1::QuotaPool>) -> v2::QuotaStatusResponse {
    v2::QuotaStatusResponse::new(pools.into_iter().map(pool_from_v1).collect())
}

fn pool_from_v1(pool: v1::QuotaPool) -> v2::QuotaPool {
    let state = pool.state.map(|state| match state {
        v1::QuotaPoolState::Available => v2::QuotaPoolState::Available,
        v1::QuotaPoolState::Exhausted => v2::QuotaPoolState::Exhausted,
        v1::QuotaPoolState::Other(state) => v2::QuotaPoolState::Other(state),
        // The protocol requires unrecognized states to be treated as unavailable.
        _ => v2::QuotaPoolState::Unavailable,
    });
    v2::QuotaPool::new(
        pool.pool_id.0,
        pool.meters.into_iter().map(meter_from_v1).collect(),
    )
    .label(pool.label)
    .description(pool.description)
    .url(pool.url)
    .state(state)
}

fn meter_from_v1(meter: v1::QuotaMeter) -> v2::QuotaMeter {
    let status = meter.status.and_then(|status| match status {
        v1::QuotaMeterStatus::Ok => Some(v2::QuotaMeterStatus::Ok),
        v1::QuotaMeterStatus::Warning => Some(v2::QuotaMeterStatus::Warning),
        v1::QuotaMeterStatus::Exceeded => Some(v2::QuotaMeterStatus::Exceeded),
        v1::QuotaMeterStatus::Other(status) => Some(v2::QuotaMeterStatus::Other(status)),
        _ => None,
    });
    v2::QuotaMeter::new(meter.meter_id.0)
        .label(meter.label)
        .used_percent(meter.used_percent)
        .used(meter.used)
        .limit(meter.limit)
        .remaining(meter.remaining)
        .unit(meter.unit)
        .window(meter.window)
        .resets_at(meter.resets_at)
        .status(status)
}

pub(super) fn update_v1(
    update: v1::QuotaStatusUpdateNotification,
    _: &mut AsyncApp,
    context: &ClientContext,
) {
    if let Some(status) = context.quota_status.upgrade() {
        status.publish(from_v1(update.pools));
    }
}

pub(super) fn update_v2(
    update: v2::QuotaStatusUpdateNotification,
    _: &mut AsyncApp,
    context: &ClientContext,
) {
    if let Some(status) = context.quota_status.upgrade() {
        status.publish(v2::QuotaStatusResponse::new(update.pools));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    fn snapshot(used_percent: f64) -> v2::QuotaStatusResponse {
        v2::QuotaStatusResponse::new(vec![v2::QuotaPool::new(
            "plan",
            vec![v2::QuotaMeter::new("seven_day").used_percent(used_percent)],
        )])
    }

    #[gpui::test]
    async fn notification_supersedes_pending_quota_query(cx: &mut TestAppContext) {
        let status = ConnectionQuotaStatus::new();
        let (reply, pending) = futures::channel::oneshot::channel();
        let query = cx.update(|cx| status.query(async move { Ok(pending.await?) }, cx));
        status.publish(snapshot(60.));
        reply.send(snapshot(40.)).expect("pending query");
        assert_eq!(query.await.expect("answer"), snapshot(40.));
        assert_eq!(*status.receiver().borrow(), Some(snapshot(60.)));
    }

    #[gpui::test]
    async fn failed_quota_query_keeps_the_last_snapshot(cx: &mut TestAppContext) {
        let status = ConnectionQuotaStatus::new();
        status.publish(snapshot(60.));
        let query = cx.update(|cx| status.query(async { anyhow::bail!("offline") }, cx));
        assert!(query.await.is_err());
        assert_eq!(*status.receiver().borrow(), Some(snapshot(60.)));
    }

    #[test]
    fn v1_quota_keeps_every_value() {
        let pools = serde_json::json!({"pools": [{
            "poolId": "plan",
            "label": "Plan usage",
            "description": "Weekly plan",
            "url": "https://example.com/usage",
            "state": "exhausted",
            "meters": [
                {
                    "meterId": "seven_day",
                    "label": "Weekly limit",
                    "usedPercent": 44.2,
                    "used": 1.0,
                    "limit": 2.0,
                    "remaining": 3.0,
                    "unit": "USD",
                    "window": "P7D",
                    "resetsAt": "2026-12-25T22:00:00Z",
                    "status": "exceeded",
                },
                {"meterId": "other", "status": "_custom"},
            ],
        }, {"poolId": "extra", "state": "_custom", "meters": []}]});
        let v1: v1::QuotaStatusResponse = serde_json::from_value(pools.clone()).expect("v1");
        assert_eq!(serde_json::to_value(from_v1(v1.pools)).expect("v2"), pools);
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn quota_stdio_is_negotiated_and_survives_disconnect(cx: &mut TestAppContext) {
        use crate::acp::{connect, set_acp_beta};
        use collections::HashMap;
        use gpui::{FutureExt as _, WeakEntity};
        use project::{
            AgentId, Project,
            agent_server_store::{AgentServerCommand, ResolvedAgentServerCommand},
        };
        use serde_json::json;
        use std::time::Duration;

        cx.update(|cx| {
            let mut settings = settings::SettingsStore::test(cx);
            settings.register_setting::<feature_flags::FeatureFlagsSettings>();
            cx.set_global(settings);
            release_channel::init("0.0.0".parse().expect("version"), cx);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("project");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        for (version, advertised) in [(1, true), (2, true), (1, false), (2, false)] {
            cx.update(|cx| set_acp_beta(version == 2, cx));
            let mut capabilities = json!({"auth": {"logout": {}}});
            if advertised {
                capabilities["quota"] = json!({});
            }
            let init = if version == 1 {
                json!({"protocolVersion":1,"agentCapabilities":capabilities,"authMethods":[{"id":"login","name":"Login"}]})
            } else {
                json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":capabilities,"authMethods":[{"type":"agent","methodId":"login","name":"Login"}]})
            };
            let command = AgentServerCommand {
                path: "/bin/sh".into(),
                args: vec!["-c".into(), r#"
queries=0
while IFS= read -r request; do
    id=${request#*\"id\":}; id=${id%%,*}
    case "$request" in
        *'"method":"initialize"'*) result=$INIT ;;
        *'"method":"quota/status"'*)
            queries=$((queries+1))
            result='{"pools":[{"poolId":"plan","meters":[{"meterId":"seven_day","usedPercent":40}]}]}' ;;
        *'"method":"logout"'*|*'"method":"auth/logout"'*)
            [ "$queries" = "$EXPECTED_QUERIES" ] || exit 42
            printf '%s\n' '{"jsonrpc":"2.0","method":"quota/status_update","params":{"pools":[{"poolId":"plan","meters":[{"meterId":"seven_day","usedPercent":60}]}]}}'
            result='{}' ;;
        *) exit 43 ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#.into()],
                env: Some(HashMap::from_iter([
                    ("INIT".into(), init.to_string()),
                    ("EXPECTED_QUERIES".into(), usize::from(advertised).to_string()),
                ])),
            };
            let connection = cx
                .spawn({
                    let project = project.clone();
                    async move |mut cx| {
                        connect(
                            AgentId::new("quota-status-test"),
                            project,
                            ResolvedAgentServerCommand::without_installation_lease(command),
                            WeakEntity::new_invalid(),
                            None,
                            HashMap::default(),
                            None,
                            &mut cx,
                        )
                        .await
                    }
                })
                .await
                .expect("connect");
            let mut reports = connection.quota_status();
            assert_eq!(reports.is_some(), advertised);
            let answer = cx.update(|cx| connection.refresh_quota_status(cx)).await;
            assert_eq!(answer.ok(), advertised.then(|| snapshot(40.)));
            if let Some(reports) = &mut reports {
                assert_eq!(*reports.borrow(), Some(snapshot(40.)));
            }
            cx.update(|cx| connection.logout(cx)).await.expect("logout");
            if let Some(reports) = &mut reports {
                if *reports.borrow() != Some(snapshot(60.)) {
                    reports
                        .changed()
                        .with_timeout(Duration::from_secs(5), &cx.executor())
                        .await
                        .expect("notification timeout")
                        .expect("status");
                }
                assert_eq!(*reports.borrow(), Some(snapshot(60.)));
            }
            connection.shutdown();
            cx.run_until_parked();
            if let Some(reports) = &mut reports {
                assert_eq!(*reports.borrow(), Some(snapshot(60.)));
            }
        }
    }

    /// An agent that, like Claude's, only learns its usage while a session is open, and
    /// otherwise repeats the last values.
    #[cfg(unix)]
    const SESSION_BOUND_AGENT: &str = r#"
used=0
known='{"pools":[]}'
open=
while IFS= read -r request; do
    printf '%s\n' "$request" >> "$LOG"
    id=${request#*\"id\":}; id=${id%%[,\}]*}
    case "$request" in
        *'"method":"initialize"'*) result=$INIT ;;
        *'"method":"session/new"'*)
            if [ "$ASKS" = 1 ]; then
                printf '{"jsonrpc":"2.0","id":900,"method":"elicitation/create","params":{"requestId":%s,"mode":"form","message":"Continue?","requestedSchema":{"type":"object","properties":{}}}}\n' "$id"
                IFS= read -r answer
                printf 'answer %s\n' "$answer" >> "$LOG"
            fi
            open=1; used=$((used+10))
            result='{"sessionId":"temporary"}' ;;
        *'"method":"quota/status"'*)
            [ "$open$HANGS" = 11 ] && continue
            if [ "$open$FAILS" = 11 ]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"offline"}}\n' "$id"
                continue
            fi
            [ -n "$open" ] && known='{"pools":[{"poolId":"plan","meters":[{"meterId":"seven_day","usedPercent":'$used'}]}]}'
            result=$known ;;
        *'"method":"session/close"'*) open=; result='{}' ;;
        *) continue ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#;

    #[cfg(unix)]
    #[gpui::test]
    async fn temporary_sessions_are_empty_and_always_closed(cx: &mut TestAppContext) {
        use crate::acp::{connect, set_acp_beta};
        use collections::HashMap;
        use gpui::{FutureExt as _, WeakEntity};
        use project::{
            AgentId, Project,
            agent_server_store::{AgentServerCommand, ResolvedAgentServerCommand},
        };
        use serde_json::{Value, json};
        use std::time::Duration;

        cx.update(|cx| {
            let mut settings = settings::SettingsStore::test(cx);
            settings.register_setting::<feature_flags::FeatureFlagsSettings>();
            cx.set_global(settings);
            release_channel::init("0.0.0".parse().expect("version"), cx);
        });
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("project");
        let project = Project::example([directory.path()], &mut cx.to_async()).await;
        for (version, behavior, can_close) in [
            (1, "", true),
            (2, "", true),
            (1, "FAILS", true),
            (2, "FAILS", true),
            (1, "HANGS", true),
            (2, "HANGS", true),
            (1, "ASKS", true),
            (2, "ASKS", true),
            (1, "", false),
        ] {
            let case = format!("v{version} {behavior} can_close={can_close}");
            cx.update(|cx| set_acp_beta(version == 2, cx));
            let init = if version == 1 {
                let session = if can_close {
                    json!({"close": {}})
                } else {
                    json!({})
                };
                json!({"protocolVersion":1,"agentCapabilities":{"quota":{},"sessionCapabilities":session}})
            } else {
                json!({"protocolVersion":2,"info":{"name":"test","version":"1"},"capabilities":{"quota":{},"session":{}}})
            };
            let log_directory = tempfile::tempdir().expect("log directory");
            let log = log_directory.path().join("requests");
            let command = AgentServerCommand {
                path: "/bin/sh".into(),
                args: vec!["-c".into(), SESSION_BOUND_AGENT.into()],
                env: Some(HashMap::from_iter([
                    ("INIT".into(), init.to_string()),
                    ("LOG".into(), log.display().to_string()),
                    (
                        if behavior.is_empty() {
                            "NONE"
                        } else {
                            behavior
                        }
                        .into(),
                        "1".into(),
                    ),
                ])),
            };
            let connection = cx
                .spawn({
                    let project = project.clone();
                    async move |mut cx| {
                        connect(
                            AgentId::new("temporary-session-test"),
                            project,
                            ResolvedAgentServerCommand::without_installation_lease(command),
                            WeakEntity::new_invalid(),
                            None,
                            HashMap::default(),
                            None,
                            &mut cx,
                        )
                        .await
                    }
                })
                .await
                .expect("connect");
            let requests = |method: &str| {
                std::fs::read_to_string(&log)
                    .expect("log")
                    .lines()
                    .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                    .filter(|request| request["method"] == method)
                    .collect::<Vec<_>>()
            };
            let timeout = Duration::from_secs(if behavior == "HANGS" { 1 } else { 5 });
            let rounds = if behavior.is_empty() && can_close {
                2
            } else {
                1
            };
            for round in 1..=rounds {
                let read = cx.update(|cx| {
                    connection
                        .clone()
                        .read_quota_in_temporary_session(project.clone(), cx)
                });
                let result = read.with_timeout(timeout, &cx.executor()).await;
                match (behavior, can_close) {
                    ("HANGS", _) => assert!(result.is_err(), "{case}"),
                    ("FAILS", _) | (_, false) => {
                        assert!(result.expect("answer").is_err(), "{case}")
                    }
                    _ => assert_eq!(
                        result.expect("answer").expect("quota"),
                        snapshot(10. * round as f64),
                        "{case}"
                    ),
                }
                // Between temporary sessions, the agent repeats what it knew.
                if behavior.is_empty() && can_close {
                    let repeated = cx.update(|cx| connection.refresh_quota_status(cx)).await;
                    assert_eq!(repeated.expect("quota"), snapshot(10. * round as f64));
                }
                let expected_sessions = if can_close { round } else { 0 };
                for _ in 0..100 {
                    cx.run_until_parked();
                    if requests("session/close").len() == expected_sessions {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert_eq!(requests("session/close").len(), expected_sessions, "{case}");
                let created = requests("session/new");
                assert_eq!(created.len(), expected_sessions, "{case}");
                for request in &created {
                    let servers = request["params"].get("mcpServers");
                    assert!(
                        servers.is_none_or(|servers| *servers == json!([])),
                        "{case}"
                    );
                }
                assert!(!connection.has_open_session(), "{case}");
            }
            if behavior == "ASKS" {
                let log = std::fs::read_to_string(&log).expect("log");
                let answer = log
                    .lines()
                    .find_map(|line| line.strip_prefix("answer "))
                    .expect("answer to the question");
                let answer: Value = serde_json::from_str(answer).expect("answer");
                assert!(answer["error"].is_object(), "{case}: {answer}");
            }
            connection.shutdown();
        }
    }
}
