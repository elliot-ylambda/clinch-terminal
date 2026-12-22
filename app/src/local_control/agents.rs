//! App-wide discovery and exact live-agent targeting for the local CLI.
use std::collections::hash_map::DefaultHasher;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use ::local_control::agents::{AgentReadParams, AgentScope, PaneReadFormat};
use ::local_control::{ActionKind, ControlError, ErrorCode, InstanceId};
use base64::Engine as _;
use serde_json::{json, Value};
use warpui::{AppContext, SingletonEntity, ViewHandle};

use super::conversation::ReadPlan;
use crate::agent_resume::AgentResumeProvider;
use crate::pane_group::{PaneGroup, PaneId};
use crate::root_view::RootView;
use crate::terminal::cli_agent_sessions::{CLIAgentSessionStatus, CLIAgentSessionsModel};
use crate::terminal::view::agent_sleep::SleepBlocker;
use crate::terminal::view::use_agent_footer::ObservedAgentState;
use crate::terminal::{CLIAgent, TerminalView};
use crate::workspace::Workspace;

pub(super) struct AgentEntry {
    pub data: Value,
    pub terminal: ViewHandle<TerminalView>,
    pub provider: AgentResumeProvider,
    pub conversation_id: Option<String>,
    pub transcript_path: Option<String>,
    pub remote: bool,
}

pub(super) struct Snapshot {
    pub tree: Value,
    pub agents: Vec<AgentEntry>,
    /// Every pane as (opaque id, `pane list` selector, readable terminal).
    pub panes: Vec<(String, String, Option<ViewHandle<TerminalView>>)>,
}

fn fingerprint(value: &Value) -> String {
    let mut hash = DefaultHasher::new();
    value.to_string().hash(&mut hash);
    format!("{:016x}", hash.finish())
}

fn opaque_id(parts: Value) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(parts.to_string())
}

/// The pane id reported by workspace tree, project inspect, and agent list. Agent ids embed it,
/// so its encoding must stay stable.
fn pane_opaque_id(
    instance: &InstanceId,
    project_id: &str,
    tab_id: &str,
    pane_id: PaneId,
) -> String {
    opaque_id(json!([
        instance.0,
        project_id,
        tab_id,
        format!("{pane_id:?}")
    ]))
}

/// The live pane an opaque pane id names, as the exact selectors other actions resolve.
pub(super) struct OpaquePane {
    pub project_id: String,
    pub tab_id: String,
    pub pane_selector: String,
}

/// Resolves a pane id minted by `pane_opaque_id`. Returns `None` for any other format, such as
/// the `pane list` selector, and `stale_target` when the id no longer names a live pane here.
pub(super) fn resolve_opaque_pane(
    instance: &InstanceId,
    id: &str,
    ctx: &AppContext,
) -> Option<Result<OpaquePane, ControlError>> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(id)
        .ok()?;
    let [owner, project_id, tab_id, pane_debug]: [String; 4] =
        serde_json::from_slice(&bytes).ok()?;
    let stale = || {
        ControlError::new(
            ErrorCode::StaleTarget,
            "pane is no longer present; discover it with workspace tree",
        )
    };
    if owner != instance.0 {
        return Some(Err(stale()));
    }
    let resolved = super::handlers::projects::resolve_project(&project_id, ctx)
        .ok()
        .and_then(|project| {
            let group = project
                .workspace
                .as_ref(ctx)
                .tab_views()
                .find(|group| group.id().to_string() == tab_id)?
                .as_ref(ctx);
            let pane_id = group
                .pane_ids()
                .find(|pane_id| format!("{pane_id:?}") == pane_debug)?;
            Some(pane_id.to_string())
        });
    Some(match resolved {
        Some(pane_selector) => Ok(OpaquePane {
            project_id,
            tab_id,
            pane_selector,
        }),
        None => Err(stale()),
    })
}

/// Tab metadata shared by workspace tree, project inspect, tab list, and tab inspect.
pub(super) fn tab_summary(
    workspace: &Workspace,
    tab_index: usize,
    group: &PaneGroup,
    ctx: &AppContext,
) -> serde_json::Map<String, Value> {
    let tab = workspace.tabs.get(tab_index);
    let section_id = tab
        .and_then(|tab| tab.group_id)
        .filter(|id| workspace.tab_groups.contains_key(id))
        .map(|id| id.0.to_string());
    let color = tab.and_then(|tab| super::handlers::projects::tab_color_value(tab.selected_color));
    let mut summary = serde_json::Map::new();
    summary.insert("name".into(), json!(group.display_title(ctx)));
    summary.insert("custom_title".into(), json!(group.custom_title(ctx)));
    summary.insert("position".into(), json!(tab_index));
    summary.insert("section_id".into(), json!(section_id));
    summary.insert("pinned".into(), json!(tab.is_some_and(|tab| tab.pinned)));
    summary.insert("color".into(), json!(color));
    summary
}

/// Enumerates root project containers rather than WorkspaceRegistry's active-project lookup.
pub(super) fn snapshot(
    instance: &InstanceId,
    scope: &AgentScope,
    ctx: &AppContext,
) -> Result<Snapshot, ControlError> {
    snapshot_with(instance, scope, true, ctx)
}

/// A snapshot without whether each agent can take a message now: `ready`, `unavailable_reason`,
/// `input_revision` and what follows from them. Working those out reads every agent's screen, and
/// recording, which runs whenever anything changes, leaves them out.
pub(super) fn snapshot_without_readiness(
    instance: &InstanceId,
    ctx: &AppContext,
) -> Result<Snapshot, ControlError> {
    snapshot_with(instance, &AgentScope::default(), false, ctx)
}

fn snapshot_with(
    instance: &InstanceId,
    scope: &AgentScope,
    with_readiness: bool,
    ctx: &AppContext,
) -> Result<Snapshot, ControlError> {
    let mut windows = Vec::new();
    let mut agents = Vec::new();
    let mut all_panes = Vec::new();
    let mut known_projects = HashSet::new();
    let mut known_sections = HashSet::new();
    for window_id in ctx.window_ids() {
        let Some(root) = ctx.root_view::<RootView>(window_id) else {
            continue;
        };
        let Some(project_window) = root.as_ref(ctx).project_window() else {
            continue;
        };
        let project_window = project_window.as_ref(ctx);
        let mut projects = Vec::new();
        for (project_index, (project_id, workspace)) in project_window.projects().enumerate() {
            let project_id = project_id.opaque_id();
            known_projects.insert(project_id.clone());
            let workspace = workspace.as_ref(ctx);
            for id in workspace.tab_groups.keys() {
                known_sections.insert(id.0.to_string());
            }
            if !scope.projects.is_empty() && !scope.projects.contains(&project_id) {
                continue;
            }
            let project_name = workspace.project_display_name(ctx);
            let mut tabs = Vec::new();
            let mut sections = Vec::new();
            let mut seen_sections = HashSet::new();
            for (tab_index, group_handle) in workspace.tab_views().enumerate() {
                let group = group_handle.as_ref(ctx);
                let tab_id = group_handle.id().to_string();
                let tab_title = group.display_title(ctx);
                let section = workspace
                    .tabs
                    .get(tab_index)
                    .and_then(|tab| tab.group_id)
                    .and_then(|id| {
                        workspace
                            .tab_groups
                            .get(&id)
                            .map(|section| (id.0.to_string(), section))
                    });
                let section_id = section.as_ref().map(|(id, _)| id.clone());
                if !scope.sections.is_empty()
                    && !section_id
                        .as_ref()
                        .is_some_and(|id| scope.sections.contains(id))
                {
                    continue;
                }
                if let Some((id, section)) = &section {
                    if seen_sections.insert(id.clone()) {
                        sections.push(json!({"section_id": id, "position": sections.len(), "name": section.name, "collapsed": section.collapsed, "pinned": section.pinned, "color": super::handlers::sections::color_value(section.color), "tab_ids": workspace.tabs.iter().filter(|tab| tab.group_id.map(|id| id.0.to_string()).as_ref() == Some(id)).map(|tab| tab.pane_group.id().to_string()).collect::<Vec<_>>()}));
                    }
                }
                let mut panes = Vec::new();
                // Include hidden/background panes as well as the ordered visible split tree.
                let mut pane_ids = group.visible_pane_ids();
                let visible: HashSet<_> = pane_ids.iter().copied().collect();
                let mut hidden: Vec<_> = group
                    .pane_ids()
                    .filter(|id| !visible.contains(id))
                    .collect();
                hidden.sort_by_key(|id| format!("{id:?}"));
                pane_ids.extend(hidden);
                for pane_id in pane_ids {
                    let pane_id_string = pane_opaque_id(instance, &project_id, &tab_id, pane_id);
                    let terminal = group.terminal_view_from_pane_id(pane_id, ctx);
                    all_panes.push((
                        pane_id_string.clone(),
                        pane_id.to_string(),
                        terminal.clone(),
                    ));
                    let mut pane = json!({"pane_id": pane_id_string, "pane_selector": pane_id.to_string(), "title": group.pane_title(pane_id, ctx), "visible": visible.contains(&pane_id), "active": group.focused_pane_id(ctx) == pane_id, "kind": "other", "content_read": false});
                    if let Some(terminal) = terminal {
                        let terminal_ref = terminal.as_ref(ctx);
                        pane["kind"] = json!("terminal");
                        pane["content_read"] = json!(true);
                        pane["cwd"] = json!(terminal_ref
                            .pwd_if_local(ctx)
                            .or_else(|| terminal_ref.pwd()));
                        if let Some(session) =
                            CLIAgentSessionsModel::as_ref(ctx).session(terminal.id())
                        {
                            let provider = match session.agent {
                                CLIAgent::Claude => {
                                    Some(("claude-code", AgentResumeProvider::Claude))
                                }
                                CLIAgent::Codex => Some(("codex", AgentResumeProvider::Codex)),
                                CLIAgent::Devin => Some(("devin", AgentResumeProvider::Devin)),
                                _ => None,
                            };
                            if let Some((provider_name, provider)) = provider {
                                let conversation_id = session.session_context.session_id.clone();
                                let agent_id = opaque_id(json!([
                                    instance.0,
                                    project_id,
                                    tab_id,
                                    pane_id_string,
                                    provider_name,
                                    conversation_id
                                ]));
                                let asleep_since = terminal_ref.agent_asleep_since();
                                // Why `agent sleep` would be refused. The tab's own rules come
                                // first: the pane can't know it is the Coordinator or on screen.
                                let on_screen = workspace.active_tab_index() == tab_index
                                    && project_window.active_project_index() == project_index;
                                let sleep_blocker = if workspace
                                    .tabs
                                    .get(tab_index)
                                    .is_some_and(|tab| tab.coordinator)
                                {
                                    Some(SleepBlocker::Coordinator)
                                } else {
                                    terminal_ref
                                        .agent_sleep_blocker(ctx)
                                        .or(on_screen.then_some(SleepBlocker::Visible))
                                };
                                let (state, state_source) = if asleep_since.is_some() {
                                    // No agent process: Clinch stopped it, or has not started it
                                    // since launch. A send or `agent wake` starts it.
                                    ("asleep", "clinch")
                                } else if session.supports_rich_status() {
                                    let state = if session.session_context.stop_reason.is_some() {
                                        "rate_limited"
                                    } else {
                                        match session.status {
                                            CLIAgentSessionStatus::Blocked { .. } => {
                                                "needs_attention"
                                            }
                                            _ if terminal_ref.cli_agent_shows_working(session) => {
                                                "working"
                                            }
                                            CLIAgentSessionStatus::Success => "turn_complete",
                                            CLIAgentSessionStatus::InProgress => "idle",
                                        }
                                    };
                                    (state, "provider_notifications")
                                } else {
                                    match terminal_ref.observed_agent_state(session) {
                                        ObservedAgentState::Working => {
                                            ("working", "terminal_screen")
                                        }
                                        ObservedAgentState::Idle => ("idle", "terminal_screen"),
                                        ObservedAgentState::Unknown => {
                                            ("unknown", "command_detection")
                                        }
                                    }
                                };
                                let (revision, unavailable) = if with_readiness {
                                    terminal_ref.local_control_agent_readiness(ctx)
                                } else {
                                    (String::new(), Some("not_checked"))
                                };
                                let background = session.background_work();
                                let data = json!({
                                    "agent_id": agent_id, "provider": provider_name, "conversation_id": conversation_id,
                                    "window_id": window_id.to_string(), "project_id": project_id, "project_name": project_name,
                                    "section_id": section_id, "section_name": section.as_ref().and_then(|(_, section)| section.name.clone()),
                                    "tab_id": tab_id, "title": tab_title, "pane_id": pane_id_string, "cwd": pane["cwd"],
                                    "state": state, "state_source": state_source,
                                    "asleep_since": asleep_since.map(|since| since.to_rfc3339()),
                                    "sleep_unavailable_reason": sleep_blocker.map(SleepBlocker::code),
                                    "input_revision": revision, "ready": unavailable.is_none(), "unavailable_reason": unavailable,
                                    "draft_source": terminal_ref.local_control_draft_source(ctx),
                                    "latest_prompt": session.latest_user_prompt_for_chrome(), "latest_response_preview": session.session_context.response,
                                    "tool_name": session.session_context.tool_name, "tool_input_preview": session.session_context.tool_input_preview,
                                    "background": {"shells": background.shells, "monitors": background.monitors, "tasks": background.tasks, "subagents": background.subagents},
                                    "capabilities": {"read": true, "send": unavailable.is_none(), "queue": true, "durable_receipts": true, "event_replay": true, "interrupt": unavailable == Some("working"), "sleep": sleep_blocker.is_none(), "wake": asleep_since.is_some()},
                                });
                                pane["kind"] = json!(provider_name);
                                pane["agent_id"] = json!(agent_id);
                                pane["conversation_id"] = json!(conversation_id);
                                pane["state"] = json!(state);
                                agents.push(AgentEntry {
                                    data,
                                    terminal: terminal.clone(),
                                    provider,
                                    conversation_id,
                                    transcript_path: session
                                        .session_context
                                        .transcript_path
                                        .clone(),
                                    remote: session.is_remote(),
                                });
                            }
                        }
                    }
                    panes.push(pane);
                }
                let mut tab = tab_summary(workspace, tab_index, group, ctx);
                tab.insert("tab_id".into(), json!(tab_id));
                tab.insert(
                    "active".into(),
                    json!(workspace.active_tab_index() == tab_index),
                );
                tab.insert("panes".into(), json!(panes));
                tabs.push(Value::Object(tab));
            }
            projects.push(json!({"project_id": project_id, "name": project_name, "position": project_index, "active": project_window.active_project_index() == project_index, "sections": sections, "tabs": tabs, "tasks": workspace.tasks}));
        }
        windows.push(json!({"window_id": window_id.to_string(), "projects": projects}));
    }
    if scope.projects.iter().any(|id| !known_projects.contains(id))
        || scope.sections.iter().any(|id| !known_sections.contains(id))
    {
        return Err(ControlError::new(
            ErrorCode::StaleTarget,
            "scope contains an unknown project or section ID; discover current IDs with workspace tree",
        ));
    }
    Ok(Snapshot {
        tree: json!({"instance_id": instance.0, "identity_lifetime": "app_instance", "windows": windows, "coverage": "all_open_projects"}),
        agents,
        panes: all_panes,
    })
}

pub(super) fn list(
    kind: ActionKind,
    instance: &InstanceId,
    scope: AgentScope,
    ctx: &AppContext,
) -> Result<Value, ControlError> {
    let snapshot = snapshot(instance, &scope, ctx)?;
    let mut data = match kind {
        ActionKind::WorkspaceTree => snapshot.tree,
        ActionKind::ProjectList => {
            json!({"instance_id": instance.0, "projects": snapshot.tree["windows"].as_array().into_iter().flatten().flat_map(|window| window["projects"].as_array().into_iter().flatten().cloned().map(|mut project| { project["window_id"] = window["window_id"].clone(); project.as_object_mut().unwrap().remove("tabs"); project })).collect::<Vec<_>>() })
        }
        _ => {
            json!({"instance_id": instance.0, "agents": snapshot.agents.into_iter().map(|agent| agent.data).collect::<Vec<_>>() })
        }
    };
    data["action"] = json!(kind.as_str());
    data["snapshot_cursor"] = json!(format!("{}:{}", instance.0, fingerprint(&data)));
    data["observed_at"] = json!(chrono::Utc::now().to_rfc3339());
    Ok(data)
}

pub(super) fn resolve(
    instance: &InstanceId,
    agent_id: &str,
    ctx: &AppContext,
) -> Result<AgentEntry, ControlError> {
    snapshot(instance, &AgentScope::default(), ctx)?
        .agents
        .into_iter()
        .find(|entry| entry.data["agent_id"].as_str() == Some(agent_id))
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::StaleTarget,
                "agent identity is no longer present in this app instance; run agent list again",
            )
        })
}

pub(super) fn read_plan(
    instance: &InstanceId,
    params: AgentReadParams,
    ctx: &AppContext,
) -> Result<ReadPlan, ControlError> {
    if params.limit == 0 || params.limit > 500 || (params.tail && params.after.is_some()) {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            "read limit must be 1–500; --tail and --after are mutually exclusive",
        ));
    }
    let entry = resolve(instance, &params.agent_id, ctx)?;
    Ok(ReadPlan {
        params,
        agent: entry.data,
        provider: entry.provider,
        session_id: entry.conversation_id,
        transcript_path: entry.transcript_path,
        remote: entry.remote,
    })
}

pub(super) fn read_pane(
    instance: &InstanceId,
    params: ::local_control::agents::PaneReadParams,
    ctx: &AppContext,
) -> Result<Value, ControlError> {
    if params.max_bytes == 0 || params.max_bytes > ::local_control::agents::MAX_READ_BYTES {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            "max_bytes must be between 1 and 262144",
        ));
    }
    // Accept the opaque id from workspace tree as well as the `pane list` selector.
    let terminal = snapshot(instance, &AgentScope::default(), ctx)?
        .panes
        .into_iter()
        .find(|(id, selector, _)| *id == params.pane_id || *selector == params.pane_id)
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::StaleTarget,
                "pane is no longer present; discover it with workspace tree",
            )
        })?
        .2
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::UnsupportedAction,
                "this pane is not a readable terminal",
            )
        })?;
    let (text, truncated) = match params.format {
        PaneReadFormat::Plain => terminal
            .as_ref(ctx)
            .local_control_searchable_text(params.max_bytes),
        PaneReadFormat::Ansi => {
            // Read past the limit so the cut can move forward to a sequence boundary.
            let bytes = terminal
                .as_ref(ctx)
                .remote_control_scrollback_bytes(params.max_bytes + ANSI_BOUNDARY_SLACK);
            let truncated = bytes.len() > params.max_bytes;
            let start = ansi_safe_start(&bytes, bytes.len().saturating_sub(params.max_bytes));
            (
                String::from_utf8_lossy(&bytes[start..]).into_owned(),
                truncated,
            )
        }
    };
    Ok(
        json!({"action": "pane.read", "pane_id": params.pane_id, "format": params.format.as_str(), "source": "bounded_terminal_snapshot", "coverage": "partial", "content_truncated": truncated, "text": text}),
    )
}

/// Extra bytes read before an ANSI cut, enough to find the end of any escape sequence there.
const ANSI_BOUNDARY_SLACK: usize = 4096;

/// The first offset at or after `min_start` that begins neither inside an escape sequence nor
/// inside a UTF-8 character, so a bounded ANSI read never starts with a broken sequence.
pub(super) fn ansi_safe_start(bytes: &[u8], min_start: usize) -> usize {
    #[derive(Clone, Copy, PartialEq)]
    enum State {
        Ground,
        Escape,
        Csi,
        String,
        StringEscape,
    }
    let mut state = State::Ground;
    for (index, &byte) in bytes.iter().enumerate() {
        if index >= min_start && state == State::Ground && (byte & 0b1100_0000) != 0b1000_0000 {
            return index;
        }
        state = match (state, byte) {
            (State::Ground, 0x1b) => State::Escape,
            (State::Ground, _) => State::Ground,
            (State::Escape, b'[') => State::Csi,
            (State::Escape, b']' | b'P' | b'_' | b'^' | b'X') => State::String,
            (State::Escape, _) => State::Ground,
            (State::Csi, 0x40..=0x7e) => State::Ground,
            (State::Csi, _) => State::Csi,
            (State::String, 0x07) => State::Ground,
            (State::String, 0x1b) => State::StringEscape,
            (State::String, _) => State::String,
            (State::StringEscape, b'\\') => State::Ground,
            (State::StringEscape, _) => State::String,
        };
    }
    bytes.len()
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;

/// Provider startup is scheduled on the exact new pane before its shell bootstraps.
pub(super) fn launch(
    instance: &InstanceId,
    params: ::local_control::agents::AgentLaunchParams,
    ctx: &mut warpui::ModelContext<super::LocalControlBridge>,
) -> Result<Value, ControlError> {
    use crate::workspace::tab_group::TabGroupId;
    let project = super::handlers::projects::resolve_project(&params.project_id, ctx)?;
    if project.workspace.as_ref(ctx).has_open_tab_context_menu() {
        return Err(ControlError::new(ErrorCode::InvalidRequest, "close the target project's tab context menu before launching; its actions retain tab positions"));
    }
    let section = params
        .section_id
        .as_deref()
        .map(|id| {
            uuid::Uuid::parse_str(id)
                .map(TabGroupId)
                .map_err(|_| ControlError::new(ErrorCode::InvalidParams, "invalid section ID"))
        })
        .transpose()?;
    if section.is_some_and(|id| !project.workspace.as_ref(ctx).tab_groups.contains_key(&id)) {
        return Err(ControlError::new(
            ErrorCode::StaleTarget,
            "section is not in the launch project",
        ));
    }
    if params.prompt.as_ref().is_some_and(|text| {
        text.trim().is_empty()
            || text.len() > ::local_control::agents::MAX_PROMPT_BYTES
            || text
                .chars()
                .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
    }) || params.title.as_ref().is_some_and(|title| {
        title.trim().is_empty() || title.len() > 256 || title.chars().any(char::is_control)
    }) {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            "invalid launch prompt or title",
        ));
    }
    let cwd = params.cwd.or_else(|| {
        project
            .workspace
            .as_ref(ctx)
            .active_header_project_dir(ctx)
            .map(|path| path.to_string_lossy().into_owned())
    });
    if cwd.as_ref().is_some_and(|cwd| {
        !std::path::Path::new(cwd).is_absolute()
            || cwd.contains('\0')
            || !std::path::Path::new(cwd).is_dir()
    }) {
        return Err(ControlError::new(
            ErrorCode::InvalidParams,
            "launch directory must be an existing absolute local directory",
        ));
    }
    let mut command = provider_launch_command(params.provider, params.prompt.as_deref());
    if let Some(cwd) = &cwd {
        command = format!("cd -- {} && {command}", shell_words::quote(cwd));
    }
    if !params.background {
        project
            .parent
            .update(ctx, |parent, ctx| parent.activate_project(project.id, ctx));
    }
    let group = project
        .workspace
        .update(ctx, |workspace, ctx| {
            workspace.launch_command_in_new_tab_placed(
                command,
                cwd,
                params.title,
                Some((params.background, section)),
                None,
                ctx,
            )
        })
        .ok_or_else(|| {
            ControlError::new(
                ErrorCode::InvalidRequest,
                "could not register provider startup; inspect project before retrying",
            )
        })?;
    let snapshot = snapshot(
        instance,
        &AgentScope {
            projects: vec![params.project_id.clone()],
            sections: vec![],
        },
        ctx,
    )?;
    let tab_id = group.id().to_string();
    let pane_id = snapshot.tree["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|window| window["projects"].as_array().into_iter().flatten())
        .flat_map(|project| project["tabs"].as_array().into_iter().flatten())
        .find(|tab| tab["tab_id"] == tab_id)
        .map(|tab| tab["panes"][0]["pane_id"].clone());
    Ok(
        json!({"action": "agent.launch", "created": true, "startup_scheduled": true,
        "project_id": params.project_id, "tab_id": tab_id, "pane_id": pane_id, "provider": params.provider,
        "background": params.background, "ready": false}),
    )
}

fn provider_launch_command(
    provider: ::local_control::agents::AgentProvider,
    prompt: Option<&str>,
) -> String {
    let mut command = match provider {
        ::local_control::agents::AgentProvider::Claude => "claude".to_owned(),
        ::local_control::agents::AgentProvider::Codex => {
            // A shared Codex daemon cannot inherit this pane's notification environment.
            // Probe on the new terminal's shell, never the UI thread; older CLIs lack this flag.
            let script = "if command codex --help 2>/dev/null | command grep -q -- --no-daemon; then exec codex --no-daemon \"$@\"; else exec codex \"$@\"; fi";
            format!("sh -c {} clinch-codex", shell_words::quote(script))
        }
        ::local_control::agents::AgentProvider::Devin => "devin".to_owned(),
    };
    if let Some(prompt) = prompt {
        command.push_str(" -- ");
        command.push_str(&shell_words::quote(prompt));
    }
    command
}

/// Rejects a request because of the agent's current state rather than a stale revision, naming
/// the readiness signal so a coordinator can act on it without reading Clinch's code.
pub(super) fn agent_unavailable(
    reason: Option<&str>,
    draft_source: Option<&str>,
    requirement: &str,
) -> ControlError {
    let state = match (reason, draft_source) {
        (None, _) => "the agent is idle and ready".to_owned(),
        (Some(reason @ "human_input_or_draft"), Some(source)) => {
            format!("unavailable_reason is {reason} (draft_source {source})")
        }
        (Some(reason), _) => format!("unavailable_reason is {reason}"),
    };
    ControlError::new(
        ErrorCode::TargetStateConflict,
        format!("{requirement}, but {state}; inspect it again"),
    )
}

pub(super) fn interrupt(
    instance: &InstanceId,
    params: ::local_control::agents::AgentInterruptParams,
    ctx: &mut warpui::ModelContext<super::LocalControlBridge>,
) -> Result<Value, ControlError> {
    let entry = resolve(instance, &params.agent_id, ctx)?;
    let terminal = entry.terminal.as_ref(ctx);
    let (_, reason) = terminal.local_control_agent_readiness(ctx);
    if reason != Some("working") {
        return Err(agent_unavailable(
            reason,
            terminal.local_control_draft_source(ctx),
            "interrupt requires a writable working agent",
        ));
    }
    if !entry.terminal.update(ctx, |terminal, ctx| {
        terminal.local_control_interrupt_agent(&params.expected_revision, ctx)
    }) {
        return Err(ControlError::new(ErrorCode::StaleTarget, "interrupt requires the current revision of a writable working agent without human input or another writer; inspect again"));
    }
    Ok(
        json!({"action": "agent.interrupt", "agent_id": params.agent_id, "interrupt_requested": true,
        "provider_confirmation": "unconfirmed"}),
    )
}

/// Finds the project and tab an agent lives in, for an action that works on its tab.
fn agent_tab(
    entry: &AgentEntry,
    ctx: &AppContext,
) -> Result<(ViewHandle<Workspace>, usize), ControlError> {
    let stale = || {
        ControlError::new(
            ErrorCode::StaleTarget,
            "agent's tab is no longer present; run agent list again",
        )
    };
    let project_id = entry.data["project_id"].as_str().ok_or_else(stale)?;
    let tab_id = entry.data["tab_id"].as_str().ok_or_else(stale)?;
    let project = super::handlers::projects::resolve_project(project_id, ctx)?;
    let index = project
        .workspace
        .as_ref(ctx)
        .tab_views()
        .position(|group| group.id().to_string() == tab_id)
        .ok_or_else(stale)?;
    Ok((project.workspace, index))
}

/// Stops an idle agent's process so its tab sleeps. Refused, with the reason, whenever the agent
/// is in use: a coordinator must never be able to stop work in progress.
pub(super) fn sleep(
    instance: &InstanceId,
    params: ::local_control::agents::AgentTargetParams,
    ctx: &mut warpui::ModelContext<super::LocalControlBridge>,
) -> Result<Value, ControlError> {
    let entry = resolve(instance, &params.agent_id, ctx)?;
    if entry.terminal.as_ref(ctx).agent_is_asleep() {
        return Ok(
            json!({"action": "agent.sleep", "agent_id": params.agent_id, "state": "asleep", "changed": false}),
        );
    }
    let (workspace, index) = agent_tab(&entry, ctx)?;
    let terminal = entry.terminal.clone();
    workspace
        .update(ctx, |workspace, ctx| {
            workspace.sleep_agent_in_tab(index, &terminal, false, ctx)
        })
        .map_err(|blocker| {
            ControlError::new(
                ErrorCode::TargetStateConflict,
                format!(
                    "agent sleep refused ({}): this session {}; inspect it again",
                    blocker.code(),
                    blocker.explanation()
                ),
            )
        })?;
    Ok(
        json!({"action": "agent.sleep", "agent_id": params.agent_id, "state": "going_to_sleep", "changed": true,
        "sleep_requested": true}),
    )
}

/// Starts an asleep agent again on its saved conversation. Waking one that is already awake
/// changes nothing.
pub(super) fn wake(
    instance: &InstanceId,
    params: ::local_control::agents::AgentTargetParams,
    ctx: &mut warpui::ModelContext<super::LocalControlBridge>,
) -> Result<Value, ControlError> {
    let entry = resolve(instance, &params.agent_id, ctx)?;
    let woke = entry
        .terminal
        .update(ctx, |terminal, ctx| terminal.wake_agent(ctx));
    Ok(
        json!({"action": "agent.wake", "agent_id": params.agent_id, "changed": woke,
        "state": if woke { "starting" } else { entry.data["state"].as_str().unwrap_or("unknown") },
        "ready": false}),
    )
}
