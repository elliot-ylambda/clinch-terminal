use std::cell::{Cell, RefCell};
use std::rc::Rc;

use chrono::TimeZone as _;
use warpui::{App, ViewHandle};

use super::*;
use crate::agent_resume::{AgentPrompt, AgentResumeProvider};
use crate::terminal::cli_agent_sessions::event::CLIAgentStopReason;
use crate::terminal::cli_agent_sessions::tests::idle_test_session;
use crate::terminal::cli_agent_sessions::{CLIAgentSession, CLIAgentSessionKey};
use crate::test_util::terminal::{add_window_with_terminal, initialize_app_for_terminal_view};

const RESUME_COMMAND: &str = "clinch_agent_resume_launch claude conversation-1";

/// A Claude Code session sitting idle at its prompt after a finished turn.
fn idle_session() -> CLIAgentSession {
    let mut session = idle_test_session(CLIAgent::Claude);
    session.status = CLIAgentSessionStatus::Success;
    session.has_observed_turn_activity = true;
    session.session_context.session_id = Some("conversation-1".into());
    session.prompt_history.prompts.push(AgentPrompt {
        timestamp: None,
        text: "fix the flaky test".into(),
    });
    session
}

/// Puts `session` in the pane with its agent running in the foreground, and returns what keeps it
/// from sleeping. The session arrives through the model, so the pane hears about it first.
fn blocker_for(
    app: &mut App,
    terminal: &ViewHandle<TerminalView>,
    session: CLIAgentSession,
) -> Option<SleepBlocker> {
    terminal.update(app, |view, ctx| {
        view.model.lock().simulate_long_running_block("claude", "");
        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
            sessions.set_session(view.view_id, session, ctx);
        });
    });
    terminal.update(app, |view, ctx| {
        // The session did not just start: that rule has its own check below.
        view.agent_session_started_at = None;
        view.agent_sleep_blocker(ctx)
    })
}

#[test]
fn an_idle_agent_may_sleep_and_anything_in_use_stays_awake() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);

        terminal.read(&app, |view, ctx| {
            assert_eq!(view.agent_sleep_blocker(ctx), Some(SleepBlocker::NoAgent));
        });
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);

        let mut working = idle_session();
        working.status = CLIAgentSessionStatus::InProgress;
        assert_eq!(
            blocker_for(&mut app, &terminal, working),
            Some(SleepBlocker::Working)
        );

        let mut asking = idle_session();
        asking.status = CLIAgentSessionStatus::Blocked { message: None };
        assert_eq!(
            blocker_for(&mut app, &terminal, asking),
            Some(SleepBlocker::WaitingOnYou)
        );

        let mut limited = idle_session();
        limited.session_context.stop_reason =
            Some(CLIAgentStopReason::UsageLimit { stated_reset: None });
        assert_eq!(
            blocker_for(&mut app, &terminal, limited),
            Some(SleepBlocker::RateLimited)
        );

        let mut shell = idle_session();
        shell.session_context.screen_background_work.shells = 1;
        assert_eq!(
            blocker_for(&mut app, &terminal, shell),
            Some(SleepBlocker::BackgroundWork)
        );
        let mut monitor = idle_session();
        monitor.session_context.screen_background_work.monitors = 1;
        assert_eq!(
            blocker_for(&mut app, &terminal, monitor),
            Some(SleepBlocker::BackgroundWork)
        );
        let mut subagent = idle_session();
        subagent
            .session_context
            .active_subagent_ids
            .insert("subagent-1".into());
        assert_eq!(
            blocker_for(&mut app, &terminal, subagent),
            Some(SleepBlocker::BackgroundWork)
        );

        let mut draft = idle_session();
        draft.draft_text = Some("half a message".into());
        assert_eq!(
            blocker_for(&mut app, &terminal, draft),
            Some(SleepBlocker::Draft)
        );

        let mut unidentified = idle_session();
        unidentified.session_context.session_id = None;
        assert_eq!(
            blocker_for(&mut app, &terminal, unidentified),
            Some(SleepBlocker::NoSavedSession)
        );

        // Opened and never prompted: there is no conversation on disk to resume, so the resume
        // command would refuse and the tab would wake as a bare shell.
        let mut unprompted = idle_session();
        unprompted.prompt_history.prompts.clear();
        assert_eq!(
            blocker_for(&mut app, &terminal, unprompted),
            Some(SleepBlocker::NoSavedSession)
        );

        // Devin comes back asleep after a restart, but a running one is never stopped.
        let mut devin = idle_session();
        devin.agent = CLIAgent::Devin;
        assert_eq!(
            blocker_for(&mut app, &terminal, devin),
            Some(SleepBlocker::NoAgent)
        );

        // Without hooks and with nothing readable on screen, nobody can say it is idle.
        let mut unreadable = idle_session();
        unreadable.received_rich_notification = false;
        assert_eq!(
            blocker_for(&mut app, &terminal, unreadable),
            Some(SleepBlocker::StatusUnknown)
        );

        let mut remote = idle_session();
        remote.remote_host = Some("user@host".into());
        assert_eq!(
            blocker_for(&mut app, &terminal, remote),
            Some(SleepBlocker::NoAgent)
        );
    });
}

#[test]
fn a_queued_message_a_recent_start_and_a_missing_agent_keep_a_pane_awake() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);

        terminal.update(&mut app, |view, ctx| {
            // Delivery is holding a coordinator message for this agent.
            view.note_queued_agent_message();
            assert_eq!(
                view.agent_sleep_blocker(ctx),
                Some(SleepBlocker::QueuedMessage)
            );
            view.agent_message_queued_at = Instant::now().checked_sub(QUEUED_MESSAGE_HOLD);
            assert_eq!(view.agent_sleep_blocker(ctx), None);

            // An agent that only just started may still be loading.
            view.agent_session_started_at = Some(Instant::now());
            let blocker = view.agent_sleep_blocker(ctx);
            assert_eq!(blocker, Some(SleepBlocker::StartedRecently));
            assert!(blocker.unwrap().yields_to_direct_request());
            view.agent_session_started_at = Instant::now().checked_sub(RECENT_START);
            assert_eq!(view.agent_sleep_blocker(ctx), None);
        });

        // The agent has exited: only a shell is left, and a shell is not put to sleep.
        let shell = add_window_with_terminal(&mut app, None);
        shell.update(&mut app, |view, ctx| {
            CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
                sessions.set_session(view.view_id, idle_session(), ctx);
            });
        });
        shell.update(&mut app, |view, ctx| {
            view.agent_session_started_at = None;
            assert_eq!(view.agent_sleep_blocker(ctx), Some(SleepBlocker::NoAgent));
        });
    });
}

/// The whole of a sleep and a wake as the pane sees it: the agent is stopped, the session stays
/// with its conversation, and waking runs the resume command for that same conversation once.
#[test]
fn sleep_keeps_the_conversation_and_waking_resumes_it() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);
        let stopped = Rc::new(RefCell::new(Vec::new()));
        let seen = stopped.clone();
        app.update(|ctx| {
            ctx.subscribe_to_view(&terminal, move |_, event, _| {
                if let Event::AgentStoppedForSleep { resume_command, .. } = event {
                    seen.borrow_mut().push(resume_command.clone());
                }
            })
        });

        terminal.update(&mut app, |view, ctx| {
            view.begin_agent_sleep(RESUME_COMMAND.to_owned(), ctx);
            assert_eq!(
                view.local_control_agent_readiness(ctx).1,
                Some("going_to_sleep"),
                "nothing may be typed into an agent that is being stopped"
            );
            assert_eq!(
                view.agent_sleep_blocker(ctx),
                Some(SleepBlocker::AlreadyAsleep)
            );
            assert!(
                !view.agent_is_asleep(),
                "not asleep until the agent has gone"
            );

            // The agent exits. An exit Clinch asked for keeps the session.
            assert!(view.agent_exited_for_sleep(ctx));
            // By the time the exit is reported as a finished command the pane may already be
            // asleep, so the exit leaves a note that it was not a failure. It is read once.
            assert!(view.take_agent_block_ended_for_sleep());
            assert!(!view.take_agent_block_ended_for_sleep());
        });
        assert_eq!(*stopped.borrow(), vec![RESUME_COMMAND.to_owned()]);
        let session = app
            .read(|ctx| {
                CLIAgentSessionsModel::as_ref(ctx)
                    .session(terminal.id())
                    .cloned()
            })
            .expect("the session stays with the pane");
        assert_eq!(
            session.session_key(),
            Some(CLIAgentSessionKey {
                provider: AgentResumeProvider::Claude,
                session_id: "conversation-1".into()
            })
        );
        assert!(
            !session.received_rich_notification && !session.has_observed_turn_activity,
            "nothing the stopped process reported is trusted after it"
        );

        // The pane group arms the resume command and hands the pane to the queue.
        let starts = Rc::new(Cell::new(0));
        let counter = starts.clone();
        let since = chrono::Utc::now();
        terminal.update(&mut app, |view, _| {
            view.defer_agent_start(Box::new(move |_| counter.set(counter.get() + 1)));
        });
        AgentRestoreQueue::handle(&app).update(&mut app, |queue, ctx| {
            queue.put_to_sleep(
                &terminal,
                b"pane".to_vec(),
                session.session_key().unwrap(),
                since,
                Box::new(|_| false),
                Rc::new(|_| {}),
                ctx,
            );
        });
        terminal.update(&mut app, |view, ctx| {
            assert_eq!(view.agent_asleep_since(), Some(since));
            assert_eq!(
                view.local_control_agent_readiness(ctx).1,
                Some("not_started")
            );
            view.mark_as_visible(ctx);
        });
        assert_eq!(starts.get(), 0, "an asleep pane on screen stays asleep");

        // A key typed into it is dropped and does not wake it: the user can't see what it would go
        // into. Only its Wake button wakes it.
        terminal.update(&mut app, |view, _| {
            view.mark_user_input_for_test();
            assert!(view.agent_sleep_saw_typing(), "the key is dropped");
            assert!(view.agent_is_asleep(), "typing does not wake it");
        });
        assert_eq!(starts.get(), 0, "typing starts nothing");
        terminal.update(&mut app, |view, ctx| {
            assert!(view.wake_agent(ctx), "the Wake button wakes it");
            // Keys while it comes up are dropped too, start nothing more, and are not mistaken
            // for the user taking the pane over from the resume command.
            view.mark_user_input_for_test();
            assert!(view.agent_sleep_saw_typing());
            assert!(!view.agent_restore_has_user_input());
            assert_eq!(
                view.agent_sleep().map(|sleep| sleep.phase.clone()),
                Some(AgentSleepPhase::Waking)
            );
            assert!(!view.wake_agent(ctx));
        });
        assert_eq!(starts.get(), 1, "the resume command runs exactly once");
        let conversation = app.read(|ctx| {
            CLIAgentSessionsModel::as_ref(ctx)
                .session(terminal.id())
                .and_then(|session| session.session_key())
                .map(|key| key.session_id)
        });
        assert_eq!(conversation.as_deref(), Some("conversation-1"));

        terminal.update(&mut app, |view, ctx| {
            view.agent_wake_settled(ctx);
            assert!(view.agent_sleep().is_none());
        });
    });
}

/// An agent deep in swap can take longer to notice the signal than Clinch waits. The pane stops
/// saying it is going to sleep, but the signal is still on its way: when the agent does exit, the
/// session is kept and the tab falls asleep, instead of the exit being taken for the user closing
/// it and the conversation dropped from the tab.
#[test]
fn an_agent_that_stops_late_still_falls_asleep_with_its_conversation() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);
        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        app.update(|ctx| {
            ctx.subscribe_to_view(&terminal, move |_, event, _| match event {
                Event::AgentSleepOverdue => seen.borrow_mut().push("overdue"),
                Event::AgentSleepCalledOff => seen.borrow_mut().push("called off"),
                Event::AgentStoppedForSleep { .. } => seen.borrow_mut().push("stopped"),
                _ => {}
            })
        });
        terminal.update(&mut app, |view, ctx| {
            // An exit while nothing is being stopped is the user closing the agent.
            assert!(!view.agent_exited_for_sleep(ctx));

            view.begin_agent_sleep(RESUME_COMMAND.to_owned(), ctx);
            let generation = view.agent_sleep_generation;
            // A timer left over from an earlier attempt does nothing.
            view.give_up_stopping_agent(generation.wrapping_sub(1), ctx);
            assert!(view.agent_is_stopping_for_sleep());
            view.give_up_stopping_agent(generation, ctx);
            assert!(view.agent_sleep().is_none(), "the card comes down");
            assert_eq!(
                view.local_control_agent_readiness(ctx).1,
                Some("going_to_sleep"),
                "it may exit at any moment, so it still takes no messages"
            );
            assert_eq!(
                view.agent_sleep_blocker(ctx),
                Some(SleepBlocker::AlreadyAsleep),
                "a second signal would not hurry it"
            );

            // It exits after all.
            assert!(view.agent_exited_for_sleep(ctx));
        });
        assert_eq!(*events.borrow(), ["overdue", "stopped"]);
        let conversation = app.read(|ctx| {
            CLIAgentSessionsModel::as_ref(ctx)
                .session(terminal.id())
                .and_then(|session| session.session_key())
                .map(|key| key.session_id)
        });
        assert_eq!(conversation.as_deref(), Some("conversation-1"));
    });
}

/// If the user types into an agent Clinch gave up waiting for, it is theirs again, and a later
/// exit is them closing it.
#[test]
fn typing_into_an_agent_that_did_not_stop_calls_the_sleep_off() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);
        let called_off = Rc::new(Cell::new(0));
        let seen = called_off.clone();
        app.update(|ctx| {
            ctx.subscribe_to_view(&terminal, move |_, event, _| {
                if matches!(event, Event::AgentSleepCalledOff) {
                    seen.set(seen.get() + 1);
                }
            })
        });
        terminal.update(&mut app, |view, ctx| {
            view.begin_agent_sleep(RESUME_COMMAND.to_owned(), ctx);
            view.give_up_stopping_agent(view.agent_sleep_generation, ctx);
            view.agent_received_user_input(ctx);
            view.agent_received_user_input(ctx);
            assert!(
                !view.agent_exited_for_sleep(ctx),
                "the exit is the user's now"
            );
            view.agent_session_started_at = None;
            assert_eq!(view.agent_sleep_blocker(ctx), None, "it can be slept again");
        });
        assert_eq!(called_off.get(), 1);
    });
}

#[test]
fn the_card_says_what_is_happening_in_plain_words() {
    let now = Local.with_ymd_and_hms(2026, 11, 13, 16, 30, 0).unwrap();
    let today = Local
        .with_ymd_and_hms(2026, 11, 13, 14, 14, 0)
        .unwrap()
        .with_timezone(&Utc);
    let last_week = Local
        .with_ymd_and_hms(2026, 11, 7, 15, 8, 0)
        .unwrap()
        .with_timezone(&Utc);
    assert_eq!(asleep_since_label(today, now), "2:14 PM");
    assert_eq!(asleep_since_label(last_week, now), "Nov 7, 3:08 PM");

    let card = |phase| {
        sleep_card_copy(
            &AgentSleep {
                since: today,
                phase,
            },
            now,
        )
    };
    let (status, body) = card(AgentSleepPhase::Asleep);
    assert_eq!(status, "Asleep since 2:14 PM");
    assert!(body.starts_with("Nothing is lost"), "{body}");
    assert!(
        !body.contains("typing"),
        "an asleep pane takes no typing: {body}"
    );
    assert_eq!(card(AgentSleepPhase::Waking).0, "Waking up…");
    assert_eq!(
        card(AgentSleepPhase::Stopping {
            resume_command: String::new()
        })
        .0,
        "Going to sleep…"
    );
}

/// The card says whose session it is, the way its row in the tab list does: the agent's logo and
/// the row's title, so the user can tell which conversation they would be waking. Clinch's session
/// titles need the Clinch app ID; nextest runs each test in its own process, so it can't leak.
#[test]
fn the_card_names_the_agent_and_the_tab_it_would_wake() {
    warp_core::channel::ChannelState::set(warp_core::channel::ChannelState::new(
        warp_core::channel::Channel::Local,
        warp_core::channel::ChannelConfig::no_backend(
            warp_core::AppId::new("sh", "clinch", "ClinchDev"),
            "clinch-test.log",
        ),
    ));
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        for agent in [CLIAgent::Claude, CLIAgent::Codex] {
            terminal.update(&mut app, |view, ctx| {
                let mut session = idle_test_session(agent);
                session.prompt_history.prompts.push(AgentPrompt {
                    timestamp: None,
                    text: "Fix the flaky test".into(),
                });
                CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
                    sessions.set_session(view.view_id, session, ctx);
                });
                view.pane_configuration.update(ctx, |configuration, ctx| {
                    configuration.clear_custom_vertical_tabs_title(ctx);
                });
            });
            terminal.read(&app, |view, ctx| {
                let (logo, title) = view.sleep_card_heading(ctx);
                assert_eq!(logo, Some(agent));
                assert_eq!(title, terminal_row_title(view, ctx), "the row's own words");
                assert_eq!(title, "Fix the flaky test", "{agent:?}");
            });

            // A name the user gave the row wins, as it does in the tab list.
            terminal.update(&mut app, |view, ctx| {
                view.pane_configuration.update(ctx, |configuration, ctx| {
                    configuration.set_custom_vertical_tabs_title("Release notes", ctx);
                });
            });
            terminal.read(&app, |view, ctx| {
                assert_eq!(view.sleep_card_heading(ctx).1, "Release notes");
            });
        }
    });
}

/// Sets the terminal title the way a title escape sequence does, and delivers the event for it.
fn set_terminal_title(view: &mut TerminalView, title: &str, ctx: &mut ViewContext<TerminalView>) {
    crate::terminal::model::ansi::Handler::set_title(
        &mut *view.model.lock(),
        Some(title.to_owned()),
    );
    view.handle_terminal_event(
        &crate::terminal::model_events::ModelEvent::Title(title.to_owned()),
        ctx,
    );
}

/// The name the pane's session keeps for its conversation, for while the agent doesn't hold it.
fn remembered_agent_title(view: &TerminalView, ctx: &AppContext) -> Option<String> {
    CLIAgentSessionsModel::as_ref(ctx)
        .session(view.view_id)
        .and_then(|session| session.session_context.agent_title.clone())
}

/// An asleep tab keeps the name its agent gave the conversation. Once the agent stops, the shell
/// holds the terminal and titles it with its directory. The row, the card over the pane and the
/// pane header keep the agent's name, through waking too, until the agent names the conversation
/// again. A different conversation in the pane doesn't inherit it.
#[test]
fn an_asleep_tab_keeps_the_name_its_agent_gave_the_conversation() {
    warp_core::channel::ChannelState::set(warp_core::channel::ChannelState::new(
        warp_core::channel::Channel::Local,
        warp_core::channel::ChannelConfig::no_backend(
            warp_core::AppId::new("sh", "clinch", "ClinchDev"),
            "clinch-test.log",
        ),
    ));
    const NAME: &str = "Magister-Marketing PR #2560 follow-ups";
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        app.update(crate::remote_control::register);
        let terminal = add_window_with_terminal(&mut app, None);
        assert_eq!(blocker_for(&mut app, &terminal, idle_session()), None);
        terminal.update(&mut app, |view, ctx| {
            view.pane_configuration.update(ctx, |configuration, ctx| {
                configuration.clear_custom_vertical_tabs_title(ctx);
            });
            set_terminal_title(view, &format!("✳ {NAME}"), ctx);
            assert_eq!(terminal_row_title(view, ctx), NAME);

            view.begin_agent_sleep(RESUME_COMMAND.to_owned(), ctx);
            assert!(view.agent_exited_for_sleep(ctx));
            // The shell has the terminal back and titles it with its directory.
            set_terminal_title(view, "..-marketing/dune-cinder", ctx);
            view.mark_agent_asleep(Utc::now(), ctx);
        });
        terminal.read(&app, |view, ctx| {
            assert_eq!(terminal_row_title(view, ctx), NAME, "the row");
            assert_eq!(view.sleep_card_heading(ctx).1, NAME, "the card");
            assert_eq!(view.agent_title_without_status(ctx).as_deref(), Some(NAME));
            assert_eq!(view.display_title_from_shell(ctx), format!("✳ {NAME}"));
            assert_eq!(
                view.pane_configuration.as_ref(ctx).title(),
                format!("✳ {NAME}"),
                "the pane header"
            );
        });

        terminal.update(&mut app, |view, ctx| {
            view.defer_agent_start(Box::new(|_| {}));
            assert!(view.wake_agent(ctx));
            // The shell runs the resume command and may title the terminal after it.
            set_terminal_title(view, "clinch_agent_resume_launch", ctx);
            assert_eq!(terminal_row_title(view, ctx), NAME, "while it wakes");
            view.agent_wake_settled(ctx);
            // The agent starts out showing only its own name.
            set_terminal_title(view, "✳ Claude Code", ctx);
            assert_eq!(terminal_row_title(view, ctx), NAME, "a bare agent name");
            set_terminal_title(view, "✳ Ship the follow-ups", ctx);
            assert_eq!(terminal_row_title(view, ctx), "Ship the follow-ups");
            // A title the shell sets, such as the command it runs, doesn't rename the conversation.
            set_terminal_title(view, "ca", ctx);
            assert_eq!(
                remembered_agent_title(view, ctx).as_deref(),
                Some("Ship the follow-ups")
            );

            // A new conversation in the same pane starts without a name of its own.
            CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
                sessions.seed_resumed_session(
                    view.view_id,
                    AgentResumeProvider::Claude,
                    "conversation-2".into(),
                    ctx,
                );
            });
            assert_eq!(remembered_agent_title(view, ctx), None);
        });
    });
}

/// A pane that opens asleep has no shell to say where it is, and its project still has to be known.
#[test]
fn a_pane_without_a_shell_knows_the_folder_its_shell_will_start_in() {
    App::test((), |mut app| async move {
        initialize_app_for_terminal_view(&mut app);
        let terminal = add_window_with_terminal(&mut app, None);
        let folder = tempfile::tempdir().unwrap();
        terminal.update(&mut app, |view, ctx| {
            view.active_block_metadata = None;
            assert_eq!(view.pwd(), None);
            assert_eq!(view.pwd_if_local(ctx), None);

            view.set_folder_without_shell(Some(folder.path().to_path_buf()));
            let expected = folder.path().to_string_lossy().into_owned();
            assert_eq!(view.pwd(), Some(expected.clone()));
            assert_eq!(view.pwd_if_local(ctx), Some(expected));
        });
    });
}

#[test]
fn every_reason_has_its_own_name_and_explanation() {
    let all = [
        SleepBlocker::NoAgent,
        SleepBlocker::AlreadyAsleep,
        SleepBlocker::Restoring,
        SleepBlocker::NoSavedSession,
        SleepBlocker::Working,
        SleepBlocker::WaitingOnYou,
        SleepBlocker::RateLimited,
        SleepBlocker::BackgroundWork,
        SleepBlocker::Draft,
        SleepBlocker::QueuedMessage,
        SleepBlocker::InUseElsewhere,
        SleepBlocker::StatusUnknown,
        SleepBlocker::StartedRecently,
        SleepBlocker::Visible,
        SleepBlocker::Coordinator,
    ];
    let codes: std::collections::HashSet<_> = all.iter().map(|blocker| blocker.code()).collect();
    let explanations: std::collections::HashSet<_> =
        all.iter().map(|blocker| blocker.explanation()).collect();
    assert_eq!(codes.len(), all.len());
    assert_eq!(explanations.len(), all.len());
    // Only the two rules that guard against a surprise give way to the user asking by name.
    let soft: Vec<_> = all
        .iter()
        .filter(|blocker| blocker.yields_to_direct_request())
        .collect();
    assert_eq!(
        soft,
        vec![&SleepBlocker::StartedRecently, &SleepBlocker::Visible]
    );
}
