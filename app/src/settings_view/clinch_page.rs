use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use ::settings::{Setting, ToggleableSetting};
#[cfg(feature = "local_fs")]
use chrono::{DateTime, Local, Utc};
#[cfg(feature = "local_fs")]
use clinch_companion_protocol::{DeviceId, DevicePlatform, PairingClaimId};
use warp_core::channel::ChannelState;
use warp_core::ui::tokens::{RADIUS_LG, RADIUS_MD, RADIUS_SM};
#[cfg(feature = "local_fs")]
use warpui::clipboard::ClipboardContent;
use warpui::color::ColorU;
use warpui::elements::{
    Align, Border, ConstrainedBox, Container, CornerRadius, CrossAxisAlignment, Element, Empty,
    Expanded, Flex, MainAxisSize, MouseStateHandle, ParentElement, Radius, Text,
};
use warpui::fonts::{Properties, Weight};
use warpui::ui_components::button::ButtonVariant;
use warpui::ui_components::components::{Coords, UiComponent, UiComponentStyles};
use warpui::ui_components::radio_buttons::{
    RadioButtonItem, RadioButtonLayout, RadioButtonStateHandle,
};
use warpui::ui_components::switch::SwitchStateHandle;
use warpui::{AppContext, Entity, SingletonEntity, TypedActionView, View, ViewContext, ViewHandle};

use super::settings_page::{
    render_body_item, render_sub_header_with_description, Category, LocalOnlyIconState, MatchData,
    PageType, SettingsPageMeta, SettingsPageViewHandle, SettingsWidget, CONTENT_FONT_SIZE,
};
use super::{SettingsSection, ToggleState};
use crate::appearance::Appearance;
use crate::drive::sharing::qr_code::{qr_matrix_for_url, QrMatrix, QUIET_ZONE_MODULES};
use crate::features::FeatureFlag;
#[cfg(feature = "local_fs")]
use crate::remote_control::{RemoteControlService, RemoteControlStatus, RemoteControlViewState};
use crate::report_if_error;
use crate::settings::{
    AutoCreateWorktreesForNewTabs, CliAgentAutoContinueOnLimitReset, CliAgentUsageSettings,
    ClinchAutomaticUpdateCheck, ClinchContinueSessionsAfterRestart, ClinchMemoryGuardLimitGb,
    ClinchSettings, ClinchSleepIdleAgentTabsAfterHours, LocalControlMode, LocalControlSettings,
    NewTabChatView, RemoveUnusedWorktrees, ShowCliAgentPlanLimits,
};
use crate::terminal::session_settings::{NotificationsSettings, SessionSettings};
use crate::ui_components::icons::Icon;
use crate::workspace::tab_settings::TabSettings;

const TAILSCALE_MAC_DOWNLOAD_URL: &str = "https://tailscale.com/download/mac";
const TAILSCALE_IOS_DOWNLOAD_URL: &str = "https://tailscale.com/download/ios";
const CLINCH_REMOTE_CONTROL_GUIDE_URL: &str = "https://clinch.sh/remote-control";

/// The short code both the phone and this Mac display for a pending pairing: the first eight
/// hex digits of the phone key's SHA-256 fingerprint. The web app derives it identically.
#[cfg(feature = "local_fs")]
fn pairing_code(fingerprint: &str) -> String {
    let code = fingerprint
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    match code.len() {
        8 => format!("{}-{}", &code[..4], &code[4..]),
        _ => code,
    }
}

#[cfg(feature = "local_fs")]
fn countdown(expires_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let seconds = (expires_at - now).num_seconds().max(0);
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(feature = "local_fs")]
fn device_activity_label(
    connected: bool,
    last_seen_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> String {
    if connected {
        return "Connected now".to_owned();
    }
    let Some(last_seen_at) = last_seen_at else {
        return "Not connected yet".to_owned();
    };
    let minutes = (now - last_seen_at).num_minutes();
    match minutes {
        ..=0 => "Last seen just now".to_owned(),
        1..=59 => format!("Last seen {minutes} min ago"),
        60..=1439 => format!("Last seen {} h ago", minutes / 60),
        _ => format!(
            "Last seen {}",
            last_seen_at.with_timezone(&Local).format("%b %-d")
        ),
    }
}

#[cfg(feature = "local_fs")]
fn platform_label(platform: &DevicePlatform) -> &'static str {
    match platform {
        DevicePlatform::Ios => "iPhone",
        DevicePlatform::Ipados => "iPad",
        DevicePlatform::Macos => "Mac",
        DevicePlatform::Android => "Android",
        DevicePlatform::Other => "Other device",
    }
}

/// Removing a phone is destructive (it must re-pair), so it takes a second click.
#[cfg(feature = "local_fs")]
#[derive(Clone, Copy, Debug, PartialEq)]
enum ArmedRemoval {
    Device(DeviceId),
    All,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ClinchSettingsPageAction {
    LocalControl,
    #[cfg(target_os = "macos")]
    InstallLocalControlCli,
    #[cfg(target_os = "macos")]
    ToggleComputerUsePermissionsHelp,
    SessionCapture,
    AgentStatusOnTabs,
    ToggleTabDetailsCard,
    AutoCreateWorktreesForNewTabs,
    RemoveUnusedWorktrees,
    NewTabChatView,
    CliAgentPlanLimits,
    CliAgentAutoContinue,
    ContinueSessionsAfterRestart,
    /// Hours without use after which an agent tab sleeps; zero turns that off.
    SleepIdleAgentTabsAfter(u32),
    /// The memory a process started from a tab may use before it is stopped; zero is off.
    MemoryGuardLimit(u32),
    AutomaticUpdateCheck,
    #[cfg(feature = "local_fs")]
    RemoteControlToggle,
    #[cfg(feature = "local_fs")]
    RemoteControlRetry,
    #[cfg(feature = "local_fs")]
    RemoteControlShowPairedPhones,
    #[cfg(feature = "local_fs")]
    RemoteControlPair,
    #[cfg(feature = "local_fs")]
    RemoteControlCancelPairing,
    #[cfg(feature = "local_fs")]
    RemoteControlApprove(PairingClaimId),
    #[cfg(feature = "local_fs")]
    RemoteControlReject(PairingClaimId),
    #[cfg(feature = "local_fs")]
    RemoteControlRevoke(DeviceId),
    #[cfg(feature = "local_fs")]
    RemoteControlRevokeAll,
    #[cfg(feature = "local_fs")]
    RemoteControlCopyLink(String),
    #[cfg(feature = "local_fs")]
    RemoteControlDismissError,
    OpenUrl(String),
}

pub struct ClinchSettingsPageView {
    page: PageType<Self>,
    local_only_icon_tooltip_states: RefCell<HashMap<String, MouseStateHandle>>,
    session_capture_enabled: bool,
    #[cfg(target_os = "macos")]
    local_control_cli_installing: bool,
    #[cfg(target_os = "macos")]
    computer_use_permissions_help_visible: bool,
    #[cfg(feature = "local_fs")]
    armed_removal: Option<ArmedRemoval>,
    #[cfg(feature = "local_fs")]
    link_copied: bool,
}

impl ClinchSettingsPageView {
    pub fn new(ctx: &mut ViewContext<Self>) -> Self {
        ctx.subscribe_to_model(&SessionSettings::handle(ctx), |_, _, _, ctx| ctx.notify());
        ctx.subscribe_to_model(&CliAgentUsageSettings::handle(ctx), |_, _, _, ctx| {
            ctx.notify()
        });
        ctx.subscribe_to_model(&ClinchSettings::handle(ctx), |_, _, _, ctx| ctx.notify());
        if FeatureFlag::WarpControlCli.is_enabled() {
            ctx.subscribe_to_model(&LocalControlSettings::handle(ctx), |_, _, _, ctx| {
                ctx.notify()
            });
        }
        #[cfg(feature = "local_fs")]
        if !ChannelState::has_backend() {
            ctx.observe(&RemoteControlService::handle(ctx), |_, _, ctx| ctx.notify());
        }

        let agent_widgets: Vec<Box<dyn SettingsWidget<View = Self>>> = vec![
            Box::new(SessionCaptureWidget::default()),
            Box::new(AgentStatusBadgesWidget::default()),
            Box::new(TabDetailsCardWidget::default()),
        ];
        let mut project_widgets: Vec<Box<dyn SettingsWidget<View = Self>>> = vec![];
        if ClinchSettings::as_ref(ctx)
            .auto_create_worktrees_for_new_tabs
            .is_supported_on_current_platform()
        {
            project_widgets.push(Box::new(AutoCreateWorktreesWidget::default()));
            project_widgets.push(Box::new(RemoveUnusedWorktreesWidget::default()));
            project_widgets.push(Box::new(NewTabChatViewWidget::default()));
        }
        let mut usage_widgets: Vec<Box<dyn SettingsWidget<View = Self>>> = vec![];
        if CliAgentUsageSettings::as_ref(ctx)
            .auto_continue_on_limit_reset
            .is_supported_on_current_platform()
        {
            usage_widgets.push(Box::new(CliAgentAutoContinueWidget::default()));
        }
        if ClinchSettings::as_ref(ctx)
            .continue_sessions_after_restart
            .is_supported_on_current_platform()
        {
            usage_widgets.push(Box::new(ContinueSessionsAfterRestartWidget::default()));
        }
        if ClinchSettings::as_ref(ctx)
            .sleep_idle_agent_tabs_after_hours
            .is_supported_on_current_platform()
        {
            usage_widgets.push(Box::new(SleepIdleAgentTabsWidget::default()));
        }
        if ClinchSettings::as_ref(ctx)
            .memory_guard_limit_gb
            .is_supported_on_current_platform()
        {
            usage_widgets.push(Box::new(MemoryGuardLimitWidget::default()));
        }
        if CliAgentUsageSettings::as_ref(ctx)
            .show_plan_limits
            .is_supported_on_current_platform()
        {
            usage_widgets.push(Box::new(CliAgentPlanLimitsWidget::default()));
        }

        let mut updates_widgets: Vec<Box<dyn SettingsWidget<View = Self>>> = vec![];
        if ClinchSettings::as_ref(ctx)
            .automatic_update_check
            .is_supported_on_current_platform()
        {
            updates_widgets.push(Box::new(AutomaticUpdateCheckWidget::default()));
        }

        let mut categories = Vec::new();
        #[cfg(feature = "local_fs")]
        if !ChannelState::has_backend() {
            categories.push(Category::new(
                "",
                vec![Box::new(RemoteControlSetupWidget::default())],
            ));
        }
        if !project_widgets.is_empty() {
            categories.push(Category::new("Projects", project_widgets));
        }
        if !ChannelState::has_backend() && FeatureFlag::WarpControlCli.is_enabled() {
            #[allow(unused_mut)]
            let mut widgets: Vec<Box<dyn SettingsWidget<View = Self>>> =
                vec![Box::new(LocalControlWidget::default())];
            #[cfg(target_os = "macos")]
            widgets.push(Box::new(LocalControlCliWidget::default()));
            categories.push(Category::new("Local control", widgets));
        }
        categories.push(Category::new("Agents", agent_widgets));
        #[cfg(target_os = "macos")]
        if !ChannelState::has_backend() {
            categories.push(Category::new(
                "Computer use",
                vec![Box::new(ComputerUsePermissionsWidget::default())],
            ));
        }
        if !usage_widgets.is_empty() {
            categories.push(Category::new("Usage", usage_widgets));
        }
        if !updates_widgets.is_empty() {
            categories.push(Category::new("Updates", updates_widgets));
        }

        Self {
            page: PageType::new_categorized(categories, Some("General")),
            local_only_icon_tooltip_states: RefCell::new(HashMap::new()),
            #[cfg(target_os = "macos")]
            session_capture_enabled: crate::agent_resume::capture_layer_enabled(),
            #[cfg(not(target_os = "macos"))]
            session_capture_enabled: false,
            #[cfg(target_os = "macos")]
            local_control_cli_installing: false,
            #[cfg(target_os = "macos")]
            computer_use_permissions_help_visible: false,
            #[cfg(feature = "local_fs")]
            armed_removal: None,
            #[cfg(feature = "local_fs")]
            link_copied: false,
        }
    }
}

impl Entity for ClinchSettingsPageView {
    type Event = ();
}

impl TypedActionView for ClinchSettingsPageView {
    type Action = ClinchSettingsPageAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        match action {
            #[cfg(target_os = "macos")]
            ClinchSettingsPageAction::ToggleComputerUsePermissionsHelp => {
                self.computer_use_permissions_help_visible =
                    !self.computer_use_permissions_help_visible;
                ctx.notify();
            }
            #[cfg(target_os = "macos")]
            ClinchSettingsPageAction::InstallLocalControlCli => {
                if self.local_control_cli_installing
                    || crate::workspace::cli_install::is_local_control_cli_installed()
                {
                    return;
                }
                self.local_control_cli_installing = true;
                let window_id = ctx.window_id();
                ctx.spawn(
                    async { crate::workspace::cli_install::install_local_control_cli() },
                    move |view, result, ctx| {
                        view.local_control_cli_installing = false;
                        let toast = match result {
                            Ok(()) => crate::view_components::DismissibleToast::success(
                                "Installed Clinch CLI for use outside Clinch.".to_owned(),
                            ),
                            Err(error) => crate::view_components::DismissibleToast::error(format!(
                                "Could not install Clinch CLI: {error}"
                            )),
                        };
                        crate::ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
                            toast_stack.add_ephemeral_toast(toast, window_id, ctx);
                        });
                        ctx.notify();
                    },
                );
                ctx.notify();
            }
            ClinchSettingsPageAction::LocalControl => {
                let next = if LocalControlSettings::as_ref(ctx).is_enabled() {
                    LocalControlMode::Disabled
                } else {
                    LocalControlMode::Enabled
                };
                let result = LocalControlSettings::handle(ctx).update(ctx, |settings, ctx| {
                    settings.local_control_mode.set_value(next, ctx)
                });
                if let Err(error) = result {
                    log::error!("could not change Clinch local control: {error:#}");
                    let window_id = ctx.window_id();
                    crate::ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
                        toast_stack.add_ephemeral_toast(
                            crate::view_components::DismissibleToast::error(format!(
                                "Could not change local control: {error:#}"
                            )),
                            window_id,
                            ctx,
                        );
                    });
                }
                ctx.notify();
            }
            ClinchSettingsPageAction::SessionCapture => {
                #[cfg(target_os = "macos")]
                {
                    let next = !self.session_capture_enabled;
                    let result = crate::agent_resume::set_capture_layer_enabled(next);
                    self.session_capture_enabled = crate::agent_resume::capture_layer_enabled();
                    let window_id = ctx.window_id();
                    crate::ToastStack::handle(ctx).update(ctx, |toast_stack, ctx| {
                        let toast = match result {
                            Ok(()) if next => crate::view_components::DismissibleToast::success(
                                "Session capture enabled".to_owned(),
                            ),
                            Ok(()) => crate::view_components::DismissibleToast::success(
                                "Session capture disabled".to_owned(),
                            ),
                            Err(error) => {
                                log::error!("could not change Clinch session capture: {error}");
                                crate::view_components::DismissibleToast::error(format!(
                                    "Could not change session capture: {error}"
                                ))
                            }
                        };
                        toast_stack.add_ephemeral_toast(toast, window_id, ctx);
                    });
                    ctx.notify();
                }
            }
            ClinchSettingsPageAction::ToggleTabDetailsCard => {
                TabSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings
                        .vertical_tabs_show_details_on_hover
                        .toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::AgentStatusOnTabs => {
                let current = SessionSettings::as_ref(ctx).notifications.value().clone();
                let next = NotificationsSettings {
                    show_agent_status_on_tabs: !current.show_agent_status_on_tabs,
                    ..current
                };
                SessionSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.notifications.set_value(next, ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::AutoCreateWorktreesForNewTabs => {
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings
                        .auto_create_worktrees_for_new_tabs
                        .toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::RemoveUnusedWorktrees => {
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.remove_unused_worktrees.toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::NewTabChatView => {
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.new_tab_chat_view.toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::CliAgentPlanLimits => {
                CliAgentUsageSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.show_plan_limits.toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::CliAgentAutoContinue => {
                CliAgentUsageSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings
                        .auto_continue_on_limit_reset
                        .toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::ContinueSessionsAfterRestart => {
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings
                        .continue_sessions_after_restart
                        .toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::SleepIdleAgentTabsAfter(hours) => {
                let hours = *hours;
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings
                        .sleep_idle_agent_tabs_after_hours
                        .set_value(hours, ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::MemoryGuardLimit(gb) => {
                let gb = *gb;
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.memory_guard_limit_gb.set_value(gb, ctx));
                });
                ctx.notify();
            }
            ClinchSettingsPageAction::AutomaticUpdateCheck => {
                ClinchSettings::handle(ctx).update(ctx, |settings, ctx| {
                    report_if_error!(settings.automatic_update_check.toggle_and_save_value(ctx));
                });
                ctx.notify();
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlToggle => {
                RemoteControlService::handle(ctx).update(ctx, |service, ctx| {
                    service.set_enabled(!service.view_state().enabled, ctx);
                });
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlRetry => {
                RemoteControlService::handle(ctx).update(ctx, |service, ctx| service.retry(ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlShowPairedPhones => {
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.show_paired_phones(ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlPair => {
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.start_pairing(ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlCancelPairing => {
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.cancel_pairing(ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlApprove(claim_id) => {
                let claim_id = *claim_id;
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.approve_pairing(claim_id, ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlReject(claim_id) => {
                let claim_id = *claim_id;
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.reject_pairing(claim_id, ctx));
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlRevoke(device_id) => {
                let target = ArmedRemoval::Device(*device_id);
                if self.armed_removal == Some(target) {
                    self.armed_removal = None;
                    let device_id = *device_id;
                    RemoteControlService::handle(ctx)
                        .update(ctx, |service, ctx| service.revoke_device(device_id, ctx));
                } else {
                    self.armed_removal = Some(target);
                }
                ctx.notify();
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlRevokeAll => {
                if self.armed_removal == Some(ArmedRemoval::All) {
                    self.armed_removal = None;
                    RemoteControlService::handle(ctx)
                        .update(ctx, |service, ctx| service.revoke_all_devices(ctx));
                } else {
                    self.armed_removal = Some(ArmedRemoval::All);
                }
                ctx.notify();
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlCopyLink(url) => {
                ctx.clipboard()
                    .write(ClipboardContent::plain_text(url.clone()));
                self.link_copied = true;
                ctx.notify();
            }
            #[cfg(feature = "local_fs")]
            ClinchSettingsPageAction::RemoteControlDismissError => {
                RemoteControlService::handle(ctx)
                    .update(ctx, |service, ctx| service.dismiss_pairing_error(ctx));
            }
            ClinchSettingsPageAction::OpenUrl(url) => ctx.open_url(url),
        }
    }
}

#[cfg(test)]
pub(crate) fn remote_control_setup_widget_id() -> &'static str {
    RemoteControlSetupWidget::static_widget_id()
}

#[derive(Default)]
struct RemoteControlSetupWidget {
    guide_mouse_state: MouseStateHandle,
    pair_mouse_state: MouseStateHandle,
    status_action_mouse_state: MouseStateHandle,
    copy_link_mouse_state: MouseStateHandle,
    phone_download_mouse_state: MouseStateHandle,
    revoke_all_mouse_state: MouseStateHandle,
    dismiss_error_mouse_state: MouseStateHandle,
    enable_switch_state: SwitchStateHandle,
    dynamic_mouse_states: RefCell<HashMap<String, MouseStateHandle>>,
}

/// What the Tailscale checklist step says and offers for a given service status.
#[cfg(feature = "local_fs")]
struct TailscaleStepCopy {
    done: bool,
    description: String,
    action: Option<(&'static str, ClinchSettingsPageAction)>,
    busy: bool,
}

#[cfg(feature = "local_fs")]
fn tailscale_step_copy(status: &RemoteControlStatus) -> TailscaleStepCopy {
    let waiting = |description: &str, action| TailscaleStepCopy {
        done: false,
        description: format!("{description} Clinch checks again automatically."),
        action,
        busy: false,
    };
    match status {
        RemoteControlStatus::Disabled => TailscaleStepCopy {
            done: false,
            description: "Clinch checks Tailscale once Remote Control is on.".to_owned(),
            action: None,
            busy: false,
        },
        RemoteControlStatus::Starting => TailscaleStepCopy {
            done: false,
            description: "Checking Tailscale…".to_owned(),
            action: None,
            busy: true,
        },
        RemoteControlStatus::TailscaleNotInstalled => waiting(
            "Install Tailscale on this Mac and sign in.",
            Some((
                "Get Tailscale for Mac",
                ClinchSettingsPageAction::OpenUrl(TAILSCALE_MAC_DOWNLOAD_URL.to_owned()),
            )),
        ),
        RemoteControlStatus::TailscaleStopped => waiting(
            "Tailscale is installed but disconnected. Open Tailscale and connect.",
            None,
        ),
        RemoteControlStatus::TailscaleSignInRequired { action_url } => waiting(
            "Sign this Mac in to Tailscale.",
            action_url.clone().map(|url| {
                (
                    "Sign in to Tailscale",
                    ClinchSettingsPageAction::OpenUrl(url),
                )
            }),
        ),
        RemoteControlStatus::TailscaleConsentRequired { action_url } => waiting(
            "Tailscale needs one-time permission to issue this Mac's private HTTPS certificate.",
            action_url
                .clone()
                .map(|url| ("Allow in Tailscale", ClinchSettingsPageAction::OpenUrl(url))),
        ),
        RemoteControlStatus::Ready { remote_url, .. } => TailscaleStepCopy {
            done: true,
            description: format!("Private address: {remote_url}"),
            action: None,
            busy: false,
        },
        RemoteControlStatus::Error { message, retryable } => TailscaleStepCopy {
            done: false,
            description: message.clone(),
            action: retryable
                .then_some(("Try again", ClinchSettingsPageAction::RemoteControlRetry)),
            busy: false,
        },
    }
}

impl RemoteControlSetupWidget {
    fn button(
        label: impl Into<String>,
        action: ClinchSettingsPageAction,
        mouse_state: MouseStateHandle,
        appearance: &Appearance,
        variant: ButtonVariant,
        disabled: bool,
    ) -> Box<dyn Element> {
        let button = appearance
            .ui_builder()
            .button(variant, mouse_state)
            .with_text_label(label.into())
            .with_style(UiComponentStyles {
                font_size: Some(CONTENT_FONT_SIZE),
                padding: Some(Coords::default().top(6.).bottom(6.).left(12.).right(12.)),
                ..Default::default()
            });
        if disabled {
            return button.disabled().build().finish();
        }
        button
            .build()
            .on_click(move |ctx, _, _| ctx.dispatch_typed_action(action.clone()))
            .finish()
    }

    fn dynamic_mouse_state(&self, key: String) -> MouseStateHandle {
        self.dynamic_mouse_states
            .borrow_mut()
            .entry(key)
            .or_default()
            .clone()
    }

    fn muted_text(text: impl Into<String>, appearance: &Appearance) -> Box<dyn Element> {
        Text::new(text.into(), appearance.ui_font_family(), CONTENT_FONT_SIZE)
            .with_color(appearance.theme().nonactive_ui_text_color().into())
            .finish()
    }

    fn strong_text(
        text: impl Into<String>,
        size: f32,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        Text::new_inline(text.into(), appearance.ui_font_family(), size)
            .with_style(Properties::default().weight(Weight::Semibold))
            .with_color(appearance.theme().active_ui_text_color().into())
            .finish()
    }

    /// One checklist row: a numbered badge that turns into a check mark once the step is done.
    #[cfg(feature = "local_fs")]
    fn render_step(
        number: usize,
        done: bool,
        busy: bool,
        title: &str,
        description: String,
        actions: Vec<Box<dyn Element>>,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        let theme = appearance.theme();
        let badge_content: Box<dyn Element> = if busy {
            ConstrainedBox::new(
                Icon::Loading
                    .to_warpui_icon(theme.active_ui_text_color())
                    .finish(),
            )
            .with_width(14.)
            .with_height(14.)
            .finish()
        } else if done {
            ConstrainedBox::new(
                Icon::Check
                    .to_warpui_icon(theme.main_text_color(theme.accent()))
                    .finish(),
            )
            .with_width(14.)
            .with_height(14.)
            .finish()
        } else {
            Text::new_inline(
                number.to_string(),
                appearance.ui_font_family(),
                CONTENT_FONT_SIZE,
            )
            .with_style(Properties::default().weight(Weight::Bold))
            .with_color(theme.main_text_color(theme.surface_2()).into())
            .finish()
        };
        let badge = ConstrainedBox::new(
            Container::new(Align::new(badge_content).finish())
                .with_background(if done {
                    theme.accent()
                } else {
                    theme.surface_2()
                })
                .with_corner_radius(CornerRadius::with_all(Radius::Percentage(50.)))
                .finish(),
        )
        .with_width(24.)
        .with_height(24.)
        .finish();

        let copy = Expanded::new(
            1.,
            Flex::column()
                .with_child(Self::strong_text(title, CONTENT_FONT_SIZE, appearance))
                .with_child(
                    Container::new(Self::muted_text(description, appearance))
                        .with_margin_top(4.)
                        .finish(),
                )
                .finish(),
        )
        .finish();

        let mut row = Flex::row()
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Start)
            .with_child(badge)
            .with_child(
                Container::new(copy)
                    .with_margin_left(12.)
                    .with_margin_right(12.)
                    .finish(),
            );
        for (index, action) in actions.into_iter().enumerate() {
            row.add_child(
                Container::new(action)
                    .with_margin_left(if index == 0 { 0. } else { 8. })
                    .finish(),
            );
        }
        Container::new(row.finish())
            .with_uniform_padding(12.)
            .with_margin_bottom(4.)
            .finish()
    }

    fn render_section_header(appearance: &Appearance) -> Box<dyn Element> {
        Container::new(render_sub_header_with_description(
            appearance,
            "Remote Control (Beta)",
            "Use Clinch from your phone over your own private Tailscale network — no Clinch \
             account or hosted relay.",
        ))
        .with_border(Border::bottom(1.).with_border_fill(appearance.theme().outline()))
        .with_margin_top(16.)
        .with_margin_bottom(12.)
        .finish()
    }

    fn render_card(
        content: Box<dyn Element>,
        emphasized: bool,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        let theme = appearance.theme();
        Container::new(content)
            .with_background(if emphasized {
                theme.surface_2()
            } else {
                theme.surface_1()
            })
            .with_border(if emphasized {
                Border::all(2.).with_border_fill(theme.accent())
            } else {
                Border::all(1.).with_border_fill(theme.outline())
            })
            .with_corner_radius(CornerRadius::with_all(RADIUS_LG))
            .with_uniform_padding(16.)
            .with_margin_top(4.)
            .with_margin_bottom(12.)
            .finish()
    }

    #[cfg(feature = "local_fs")]
    fn render_pairing_error(&self, message: &str, appearance: &Appearance) -> Box<dyn Element> {
        let theme = appearance.theme();
        Container::new(
            Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    ConstrainedBox::new(
                        Icon::AlertCircle
                            .to_warpui_icon(theme.ui_error_color().into())
                            .finish(),
                    )
                    .with_width(16.)
                    .with_height(16.)
                    .finish(),
                )
                .with_child(
                    Expanded::new(
                        1.,
                        Container::new(
                            Text::new(
                                message.to_owned(),
                                appearance.ui_font_family(),
                                CONTENT_FONT_SIZE,
                            )
                            .with_color(theme.active_ui_text_color().into())
                            .finish(),
                        )
                        .with_margin_left(8.)
                        .with_margin_right(8.)
                        .finish(),
                    )
                    .finish(),
                )
                .with_child(Self::button(
                    "Dismiss",
                    ClinchSettingsPageAction::RemoteControlDismissError,
                    self.dismiss_error_mouse_state.clone(),
                    appearance,
                    ButtonVariant::Text,
                    false,
                ))
                .finish(),
        )
        .with_background(theme.surface_1())
        .with_border(Border::all(1.).with_border_fill(theme.ui_error_color()))
        .with_corner_radius(CornerRadius::with_all(RADIUS_MD))
        .with_uniform_padding(10.)
        .with_margin_bottom(12.)
        .finish()
    }

    #[cfg(feature = "local_fs")]
    fn render_qr_card(
        invitation: &clinch_companion_protocol::PairingInvitation,
        now: DateTime<Utc>,
        appearance: &Appearance,
    ) -> Option<Box<dyn Element>> {
        let matrix = qr_matrix_for_url(&invitation.pairing_url).ok()?;
        let copy = Flex::column()
            .with_child(Self::strong_text(
                "Scan with your phone's camera",
                CONTENT_FONT_SIZE + 2.,
                appearance,
            ))
            .with_child(
                Container::new(Self::muted_text(
                    "Your phone opens Clinch in the browser and shows a short code. You'll \
                     confirm the same code here before it gets access.",
                    appearance,
                ))
                .with_margin_top(6.)
                .finish(),
            )
            .with_child(
                Container::new(Self::muted_text(
                    format!(
                        "New code in {} — it refreshes on its own.",
                        countdown(invitation.expires_at, now)
                    ),
                    appearance,
                ))
                .with_margin_top(10.)
                .finish(),
            )
            .finish();
        Some(Self::render_card(
            Flex::row()
                .with_main_axis_size(MainAxisSize::Max)
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    Container::new(Self::render_qr_matrix(&matrix))
                        .with_background(ColorU::white())
                        .with_uniform_padding(10.)
                        .with_corner_radius(CornerRadius::with_all(RADIUS_MD))
                        .finish(),
                )
                .with_child(
                    Expanded::new(1., Container::new(copy).with_margin_left(20.).finish()).finish(),
                )
                .finish(),
            false,
            appearance,
        ))
    }

    #[cfg(feature = "local_fs")]
    fn render_pending_pairing_panel(
        &self,
        state: &RemoteControlViewState,
        now: DateTime<Utc>,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        let theme = appearance.theme();
        let mut panel = Flex::column();
        for (index, claim) in state.pending_claims.iter().enumerate() {
            let code = Container::new(
                Text::new_inline(
                    pairing_code(&claim.public_key_fingerprint),
                    appearance.monospace_font_family(),
                    CONTENT_FONT_SIZE + 14.,
                )
                .with_style(Properties::default().weight(Weight::Bold))
                .with_color(theme.active_ui_text_color().into())
                .finish(),
            )
            .with_background(theme.surface_1())
            .with_corner_radius(CornerRadius::with_all(RADIUS_MD))
            .with_padding_top(8.)
            .with_padding_bottom(8.)
            .with_padding_left(14.)
            .with_padding_right(14.)
            .finish();
            let buttons = Flex::row()
                .with_child(Self::button(
                    "Approve",
                    ClinchSettingsPageAction::RemoteControlApprove(claim.id),
                    self.dynamic_mouse_state(format!("approve-{}", claim.id)),
                    appearance,
                    ButtonVariant::Accent,
                    false,
                ))
                .with_child(
                    Container::new(Self::button(
                        "Reject",
                        ClinchSettingsPageAction::RemoteControlReject(claim.id),
                        self.dynamic_mouse_state(format!("reject-{}", claim.id)),
                        appearance,
                        ButtonVariant::Secondary,
                        false,
                    ))
                    .with_margin_left(8.)
                    .finish(),
                )
                .finish();
            panel.add_child(
                Container::new(
                    Flex::column()
                        .with_child(Self::strong_text(
                            format!(
                                "Approve {}?",
                                if claim.device_name.trim().is_empty() {
                                    platform_label(&claim.platform)
                                } else {
                                    claim.device_name.as_str()
                                }
                            ),
                            CONTENT_FONT_SIZE + 4.,
                            appearance,
                        ))
                        .with_child(
                            Container::new(Self::muted_text(
                                "Only approve if your phone shows this same code:",
                                appearance,
                            ))
                            .with_margin_top(6.)
                            .with_margin_bottom(10.)
                            .finish(),
                        )
                        .with_child(
                            Flex::row()
                                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                                .with_child(code)
                                .with_child(
                                    Container::new(Self::muted_text(
                                        format!("Expires in {}", countdown(claim.expires_at, now)),
                                        appearance,
                                    ))
                                    .with_margin_left(14.)
                                    .finish(),
                                )
                                .finish(),
                        )
                        .with_child(Container::new(buttons).with_margin_top(14.).finish())
                        .finish(),
                )
                .with_margin_top(if index == 0 { 0. } else { 16. })
                .finish(),
            );
        }
        Self::render_card(panel.finish(), true, appearance)
    }

    #[cfg(feature = "local_fs")]
    fn render_paired_devices(
        &self,
        state: &RemoteControlViewState,
        armed: Option<ArmedRemoval>,
        now: DateTime<Utc>,
        appearance: &Appearance,
    ) -> Box<dyn Element> {
        let theme = appearance.theme();
        let mut list = Flex::column().with_child(
            Container::new(Self::strong_text(
                "Paired phones",
                CONTENT_FONT_SIZE,
                appearance,
            ))
            .with_margin_top(8.)
            .with_margin_bottom(8.)
            .finish(),
        );
        for device in &state.paired_devices {
            let armed_here = armed == Some(ArmedRemoval::Device(device.id));
            let status_dot = ConstrainedBox::new(
                Container::new(Empty::new().finish())
                    .with_background_color(if device.connected {
                        theme.ansi_fg_green()
                    } else {
                        theme.nonactive_ui_text_color().into()
                    })
                    .with_corner_radius(CornerRadius::with_all(RADIUS_SM))
                    .finish(),
            )
            .with_width(8.)
            .with_height(8.)
            .finish();
            let name = if device.name.trim().is_empty() {
                platform_label(&device.platform).to_owned()
            } else {
                device.name.clone()
            };
            list.add_child(
                Container::new(
                    Flex::row()
                        .with_main_axis_size(MainAxisSize::Max)
                        .with_cross_axis_alignment(CrossAxisAlignment::Center)
                        .with_child(status_dot)
                        .with_child(
                            Expanded::new(
                                1.,
                                Container::new(
                                    Flex::column()
                                        .with_child(Self::strong_text(
                                            name,
                                            CONTENT_FONT_SIZE,
                                            appearance,
                                        ))
                                        .with_child(
                                            Container::new(Self::muted_text(
                                                device_activity_label(
                                                    device.connected,
                                                    device.last_seen_at,
                                                    now,
                                                ),
                                                appearance,
                                            ))
                                            .with_margin_top(2.)
                                            .finish(),
                                        )
                                        .finish(),
                                )
                                .with_margin_left(10.)
                                .finish(),
                            )
                            .finish(),
                        )
                        .with_child(Self::button(
                            if armed_here {
                                "Click again to remove"
                            } else {
                                "Remove"
                            },
                            ClinchSettingsPageAction::RemoteControlRevoke(device.id),
                            self.dynamic_mouse_state(format!("revoke-{}", device.id)),
                            appearance,
                            if armed_here {
                                ButtonVariant::Error
                            } else {
                                ButtonVariant::Secondary
                            },
                            false,
                        ))
                        .finish(),
                )
                .with_border(Border::all(1.).with_border_fill(theme.outline()))
                .with_corner_radius(CornerRadius::with_all(RADIUS_MD))
                .with_uniform_padding(10.)
                .with_margin_bottom(8.)
                .finish(),
            );
        }
        if state.paired_devices.len() > 1 {
            let armed_all = armed == Some(ArmedRemoval::All);
            list.add_child(Self::button(
                if armed_all {
                    "Click again to remove every phone"
                } else {
                    "Remove all phones"
                },
                ClinchSettingsPageAction::RemoteControlRevokeAll,
                self.revoke_all_mouse_state.clone(),
                appearance,
                if armed_all {
                    ButtonVariant::Error
                } else {
                    ButtonVariant::Secondary
                },
                false,
            ));
        }
        list.add_child(
            Container::new(Self::muted_text(
                "A removed phone must scan a new code to connect again.",
                appearance,
            ))
            .with_margin_top(6.)
            .with_margin_bottom(8.)
            .finish(),
        );
        list.finish()
    }

    fn render_qr_matrix(matrix: &QrMatrix) -> Box<dyn Element> {
        const QR_SIZE: f32 = 208.;
        let modules_with_quiet_zone = matrix.width().saturating_add(QUIET_ZONE_MODULES * 2);
        let module_size = QR_SIZE / modules_with_quiet_zone as f32;
        let mut column = Flex::column().with_main_axis_size(MainAxisSize::Max);
        for y in 0..modules_with_quiet_zone {
            let mut row = Flex::row().with_main_axis_size(MainAxisSize::Max);
            for x in 0..modules_with_quiet_zone {
                let matrix_x = x.saturating_sub(QUIET_ZONE_MODULES);
                let matrix_y = y.saturating_sub(QUIET_ZONE_MODULES);
                let dark = x >= QUIET_ZONE_MODULES
                    && y >= QUIET_ZONE_MODULES
                    && matrix_x < matrix.width()
                    && matrix_y < matrix.width()
                    && matrix.is_dark(matrix_x, matrix_y);
                row.add_child(
                    ConstrainedBox::new(
                        Container::new(Empty::new().finish())
                            .with_background(if dark {
                                ColorU::black()
                            } else {
                                ColorU::white()
                            })
                            .finish(),
                    )
                    .with_width(module_size)
                    .with_height(module_size)
                    .finish(),
                );
            }
            column.add_child(row.finish());
        }
        ConstrainedBox::new(column.finish())
            .with_width(QR_SIZE)
            .with_height(QR_SIZE)
            .finish()
    }

    fn render_privacy_note(appearance: &Appearance) -> Box<dyn Element> {
        Container::new(
            Flex::row()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_child(
                    ConstrainedBox::new(
                        Icon::Lock
                            .to_warpui_icon(appearance.theme().nonactive_ui_text_color())
                            .finish(),
                    )
                    .with_width(16.)
                    .with_height(16.)
                    .finish(),
                )
                .with_child(
                    Container::new(Self::muted_text(
                        "No Clinch account, relay, or Remote Control analytics are involved. \
                         The gateway listens only on this Mac and Tailscale privately proxies \
                         it inside your tailnet. Tailscale requires its own account and is \
                         governed by its own plan and privacy terms.",
                        appearance,
                    ))
                    .with_margin_left(8.)
                    .finish(),
                )
                .finish(),
        )
        .with_margin_top(4.)
        .finish()
    }

    #[cfg(feature = "local_fs")]
    fn render_native(
        &self,
        view: &ClinchSettingsPageView,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let service = RemoteControlService::as_ref(app);
        let paired_phones_loaded = service.paired_phones_loaded();
        let state = service.view_state().clone();
        let now = Utc::now();
        let mut content = Flex::column().with_child(Self::render_section_header(appearance));

        let enable_switch = appearance
            .ui_builder()
            .switch(self.enable_switch_state.clone())
            .check(state.enabled)
            .build()
            .on_click(|ctx, _, _| {
                ctx.dispatch_typed_action(ClinchSettingsPageAction::RemoteControlToggle)
            })
            .finish();
        content.add_child(Self::render_step(
            1,
            state.enabled,
            false,
            "Turn on Remote Control",
            "Starts a private companion on this Mac. Turning it off ends live phone sessions; \
             paired phones stay paired."
                .to_owned(),
            vec![enable_switch],
            appearance,
        ));

        let tailscale = tailscale_step_copy(&state.status);
        let mut tailscale_actions = Vec::new();
        if let Some((label, action)) = tailscale.action {
            tailscale_actions.push(Self::button(
                label,
                action,
                self.status_action_mouse_state.clone(),
                appearance,
                ButtonVariant::Secondary,
                false,
            ));
        }
        if let RemoteControlStatus::Ready { remote_url, .. } = &state.status {
            tailscale_actions.push(Self::button(
                if view.link_copied {
                    "Copied"
                } else {
                    "Copy link"
                },
                ClinchSettingsPageAction::RemoteControlCopyLink(remote_url.clone()),
                self.copy_link_mouse_state.clone(),
                appearance,
                ButtonVariant::Secondary,
                false,
            ));
        }
        content.add_child(Self::render_step(
            2,
            tailscale.done,
            tailscale.busy,
            "Tailscale on this Mac",
            tailscale.description,
            tailscale_actions,
            appearance,
        ));

        let pairing_active = state.active_invitation.is_some() || !state.pending_claims.is_empty();
        let pair_description = if !state.status.is_ready() {
            "Available once the steps above are done.".to_owned()
        } else if !state.pending_claims.is_empty() {
            "A phone scanned the code — confirm it below.".to_owned()
        } else {
            "Your phone needs Tailscale too, signed in to the same account.".to_owned()
        };
        let mut pair_actions = vec![Self::button(
            "Get Tailscale for iPhone",
            ClinchSettingsPageAction::OpenUrl(TAILSCALE_IOS_DOWNLOAD_URL.to_owned()),
            self.phone_download_mouse_state.clone(),
            appearance,
            ButtonVariant::Secondary,
            false,
        )];
        pair_actions.push(if pairing_active {
            Self::button(
                "Cancel",
                ClinchSettingsPageAction::RemoteControlCancelPairing,
                self.pair_mouse_state.clone(),
                appearance,
                ButtonVariant::Secondary,
                false,
            )
        } else {
            Self::button(
                "Pair a phone",
                ClinchSettingsPageAction::RemoteControlPair,
                self.pair_mouse_state.clone(),
                appearance,
                ButtonVariant::Accent,
                !state.status.is_ready(),
            )
        });
        content.add_child(Self::render_step(
            3,
            !state.paired_devices.is_empty(),
            false,
            "Pair a phone",
            pair_description,
            pair_actions,
            appearance,
        ));

        if let Some(message) = &state.pairing_error {
            content.add_child(self.render_pairing_error(message, appearance));
        }
        if !state.pending_claims.is_empty() {
            content.add_child(self.render_pending_pairing_panel(&state, now, appearance));
        } else if let Some(card) = state
            .active_invitation
            .as_ref()
            .and_then(|invitation| Self::render_qr_card(invitation, now, appearance))
        {
            content.add_child(card);
        }

        if !paired_phones_loaded {
            content.add_child(
                Container::new(Self::button(
                    "Show paired phones",
                    ClinchSettingsPageAction::RemoteControlShowPairedPhones,
                    self.dynamic_mouse_state("show-paired-phones".to_owned()),
                    appearance,
                    ButtonVariant::Secondary,
                    false,
                ))
                .with_margin_top(4.)
                .with_margin_bottom(8.)
                .finish(),
            );
        } else if state.paired_devices.is_empty() {
            content.add_child(
                Container::new(
                    Text::new_inline(
                        "No paired phones",
                        appearance.ui_font_family(),
                        CONTENT_FONT_SIZE,
                    )
                    .with_color(appearance.theme().nonactive_ui_text_color().into())
                    .finish(),
                )
                .with_margin_top(4.)
                .with_margin_bottom(8.)
                .finish(),
            );
        }

        if !state.paired_devices.is_empty() {
            content.add_child(self.render_paired_devices(
                &state,
                view.armed_removal,
                now,
                appearance,
            ));
        }

        content.add_child(Self::render_privacy_note(appearance));
        content.add_child(
            Container::new(Self::button(
                "Setup and security guide",
                ClinchSettingsPageAction::OpenUrl(CLINCH_REMOTE_CONTROL_GUIDE_URL.to_owned()),
                self.guide_mouse_state.clone(),
                appearance,
                ButtonVariant::Secondary,
                false,
            ))
            .with_margin_top(8.)
            .finish(),
        );
        content.finish()
    }
}

impl SettingsWidget for RemoteControlSetupWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch remote control mobile phone iphone ipad tailscale tailnet qr pairing private \
         network 5g wifi no account telemetry web app pwa"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        #[cfg(feature = "local_fs")]
        {
            self.render_native(view, appearance, app)
        }
        #[cfg(not(feature = "local_fs"))]
        {
            let _ = (view, app);
            Flex::column()
                .with_child(Self::render_section_header(appearance))
                .with_child(Self::render_card(
                    Self::muted_text(
                        "Remote Control requires the native Clinch app on macOS, which hosts \
                         the private companion.",
                        appearance,
                    ),
                    false,
                    appearance,
                ))
                .with_child(Self::render_privacy_note(appearance))
                .finish()
        }
    }
}

#[derive(Default)]
struct LocalControlWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for LocalControlWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "local control clinch ctrl cli automation scripting enabled disabled keychain recovery"
    }

    fn render(
        &self,
        _view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let settings = LocalControlSettings::as_ref(app);
        let switch = appearance
            .ui_builder()
            .switch(self.switch_state.clone())
            .check(settings.is_enabled())
            .build()
            .on_click(|ctx, _, _| {
                ctx.dispatch_typed_action(ClinchSettingsPageAction::LocalControl);
            })
            .finish();
        let mut description = "Allow programs running as your macOS user, including Claude Code \
            and Codex, to inspect and manage Clinch tabs through the Clinch CLI. Access stays on \
            this Mac. Clinch includes the CLI; no separate installation is needed."
            .to_owned();
        if settings.load_error().is_some() {
            description.push_str(
                " Your saved choice could not be read, so local control is off. Turn it on here to save your choice again."
            );
        }
        render_body_item::<ClinchSettingsPageAction>(
            "Allow local control".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            switch,
            Some(description),
        )
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct LocalControlCliWidget {
    mouse_state: MouseStateHandle,
}

#[cfg(target_os = "macos")]
impl SettingsWidget for LocalControlCliWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch cli command install global local control"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        _app: &AppContext,
    ) -> Box<dyn Element> {
        let installed = crate::workspace::cli_install::is_local_control_cli_installed();
        let label = if installed {
            "Installed"
        } else if view.local_control_cli_installing {
            "Installing…"
        } else {
            "Install command"
        };
        let mut button = appearance
            .ui_builder()
            .button(ButtonVariant::Secondary, self.mouse_state.clone())
            .with_text_label(label.to_owned());
        let disabled = installed || view.local_control_cli_installing;
        if disabled {
            button = button.disabled();
        }
        let button = if disabled {
            button.build().finish()
        } else {
            button
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::InstallLocalControlCli);
                })
                .finish()
        };
        render_body_item::<ClinchSettingsPageAction>(
            "Use Clinch CLI in other terminals".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            button,
            Some(
                "Optionally install the clinch command on your PATH for use outside Clinch.".into(),
            ),
        )
    }
}

/// On-demand guidance only: rendering this widget never checks, requests, or resets TCC access.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct ComputerUsePermissionsWidget {
    guide_mouse_state: MouseStateHandle,
    accessibility_mouse_state: MouseStateHandle,
    screen_recording_mouse_state: MouseStateHandle,
}

#[cfg(target_os = "macos")]
impl SettingsWidget for ComputerUsePermissionsWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "computer use macos permissions privacy accessibility screen recording system audio \
         claude denied troubleshooting upgrade enabled restart"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        _app: &AppContext,
    ) -> Box<dyn Element> {
        let guide_button = appearance
            .ui_builder()
            .button(ButtonVariant::Secondary, self.guide_mouse_state.clone())
            .with_text_label(if view.computer_use_permissions_help_visible {
                "Hide guide".to_owned()
            } else {
                "Setup and troubleshooting".to_owned()
            })
            .build()
            .on_click(|ctx, _, _| {
                ctx.dispatch_typed_action(
                    ClinchSettingsPageAction::ToggleComputerUsePermissionsHelp,
                );
            })
            .finish();
        let mut content = Flex::column().with_child(render_body_item::<ClinchSettingsPageAction>(
            "macOS permissions".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            guide_button,
            Some(
                "Screen Recording and Accessibility are needed when an agent uses your screen \
                 or controls other apps. Ordinary terminal use does not need these permissions."
                    .into(),
            ),
        ));
        if !view.computer_use_permissions_help_visible {
            return content.finish();
        }

        let app_id = ChannelState::app_id();
        let app_name = app_id.application_name();
        content.add_child(render_sub_header_with_description(
            appearance,
            "First-time setup",
            format!(
                "When your agent asks for computer use access, enable {app_name} in both panes \
                 below. If it is missing, use + to add the copy of {app_name}.app you are running. \
                 Then quit and reopen {app_name}, resume the agent, and retry computer use. \
                 These buttons only open System Settings; you choose whether to grant access."
            ),
        ));
        for (label, description, url, mouse_state) in [
            (
                "Accessibility",
                "Allows an agent to click, type, and scroll in other apps.",
                "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
                self.accessibility_mouse_state.clone(),
            ),
            (
                "Screen & System Audio Recording",
                "Screen Recording allows an agent to see your screen. Use the screen-recording list, not the audio-only list.",
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
                self.screen_recording_mouse_state.clone(),
            ),
        ] {
            let button = appearance
                .ui_builder()
                .button(ButtonVariant::Secondary, mouse_state)
                .with_text_label("Open Settings".to_owned())
                .build()
                .on_click(move |ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::OpenUrl(url.to_owned()));
                })
                .finish();
            content.add_child(render_body_item::<ClinchSettingsPageAction>(
                label.into(),
                None,
                LocalOnlyIconState::Hidden,
                ToggleState::Enabled,
                appearance,
                button,
                Some(description.into()),
            ));
        }
        content.add_child(render_sub_header_with_description(
            appearance,
            "Enabled, but still denied?",
            format!(
                "After an upgrade, macOS may keep permissions for an older copy of {app_name}. \
                 The switches can appear on while access is denied. If restarting did not help:\n\n\
                 1. Save your work and quit {app_name}.\n\
                 2. In each pane above, select {app_name} and click − to remove its entry.\n\
                 3. Click +, choose the current {app_name}.app (normally in Applications), and \
                 enable it. Do this for both Accessibility and Screen Recording.\n\
                 4. Reopen {app_name}, resume the agent, and retry computer use.\n\n\
                 Use the same app copy you granted access to. Clinch Dev has separate permissions."
            ),
        ));
        content.finish()
    }
}

#[derive(Default)]
struct SessionCaptureWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for SessionCaptureWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude codex session capture restore resume hooks integration local conversations \
         enable disable remove"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        _app: &AppContext,
    ) -> Box<dyn Element> {
        let switch = appearance
            .ui_builder()
            .switch(self.switch_state.clone())
            .check(view.session_capture_enabled)
            .build()
            .on_click(|ctx, _, _| {
                ctx.dispatch_typed_action(ClinchSettingsPageAction::SessionCapture);
            })
            .finish();

        render_body_item::<ClinchSettingsPageAction>(
            "Claude Code, Codex and Devin session capture".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            switch,
            Some(
                "Enabled by default so Clinch can reconnect restored panes to their Claude Code or \
                 Codex conversations and list recent conversations for reopening. It adds clearly \
                 marked hooks to ~/.claude/settings.json and ~/.codex/config.toml, installs helper \
                 executables in ~/.warp/agent-resume-bin/, stores local pane/session metadata and \
                 prompt mirrors in ~/.warp/agent-resume/, and records the setting plus a non-secret \
                 receipt in Clinch's Application Support directory. Turning it off removes the \
                 hooks and helpers, remembers the setting, and keeps captured metadata. \
                 Notification plugins are separate."
                    .into(),
            ),
        )
    }
}

impl View for ClinchSettingsPageView {
    fn ui_name() -> &'static str {
        "ClinchSettingsPage"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        self.page.render(self, app)
    }
}

impl SettingsPageMeta for ClinchSettingsPageView {
    fn section() -> SettingsSection {
        SettingsSection::Clinch
    }

    fn should_render(&self, _ctx: &AppContext) -> bool {
        true
    }

    fn update_filter(&mut self, query: &str, ctx: &mut ViewContext<Self>) -> MatchData {
        self.page.update_filter(query, ctx)
    }

    fn scroll_to_widget(&mut self, widget_id: &'static str) {
        self.page.scroll_to_widget(widget_id)
    }

    fn clear_highlighted_widget(&mut self) {
        self.page.clear_highlighted_widget();
    }
}

impl From<ViewHandle<ClinchSettingsPageView>> for SettingsPageViewHandle {
    fn from(view_handle: ViewHandle<ClinchSettingsPageView>) -> Self {
        SettingsPageViewHandle::Clinch(view_handle)
    }
}

#[derive(Default)]
struct AgentStatusBadgesWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for AgentStatusBadgesWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude codex cli agent status badges tabs attention"
    }

    fn render(
        &self,
        _view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = SessionSettings::as_ref(app)
            .notifications
            .show_agent_status_on_tabs;
        render_body_item::<ClinchSettingsPageAction>(
            "Show agent status badges on tabs".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::AgentStatusOnTabs);
                })
                .finish(),
            Some(
                "Show Claude Code, Codex and Devin status on terminal tabs when an agent is working, \
                 finished, or needs attention."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct TabDetailsCardWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for TabDetailsCardWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch sidebar vertical tabs hover details card branch folder pull request prompt"
    }

    fn render(
        &self,
        _view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *TabSettings::as_ref(app)
            .vertical_tabs_show_details_on_hover
            .value();
        render_body_item::<ClinchSettingsPageAction>(
            "Show tab details on hover".into(),
            None,
            LocalOnlyIconState::Hidden,
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::ToggleTabDetailsCard);
                })
                .finish(),
            Some(
                "Pausing on a tab in the sidebar shows its status, branch, folder, pull request \
                 and last prompt."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct AutoCreateWorktreesWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for AutoCreateWorktreesWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch projects git worktree worktrees new tabs main isolated branches automatic"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *ClinchSettings::as_ref(app).auto_create_worktrees_for_new_tabs;
        render_body_item::<ClinchSettingsPageAction>(
            "Create new tabs in Git worktrees".into(),
            None,
            LocalOnlyIconState::for_setting(
                AutoCreateWorktreesForNewTabs::storage_key(),
                AutoCreateWorktreesForNewTabs::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(
                        ClinchSettingsPageAction::AutoCreateWorktreesForNewTabs,
                    );
                })
                .finish(),
            Some(
                "When the active project is a local Git repository with a main branch, give \
                 ordinary new terminal and Agent tabs a linked worktree of their own. A new tab \
                 takes an unused worktree when there is one, keeping its dependencies."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct RemoveUnusedWorktreesWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for RemoveUnusedWorktreesWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch projects git worktree worktrees remove clean up cleanup unused orphaned disk space"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *ClinchSettings::as_ref(app).remove_unused_worktrees;
        render_body_item::<ClinchSettingsPageAction>(
            "Remove unused worktrees".into(),
            None,
            LocalOnlyIconState::for_setting(
                RemoveUnusedWorktrees::storage_key(),
                RemoveUnusedWorktrees::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::RemoveUnusedWorktrees);
                })
                .finish(),
            Some(
                "Remove Clinch's worktrees nothing has used for a week, keeping the three most \
                 recently used for new tabs. A worktree with changes, untracked files, commits \
                 missing from main, or ignored files that can't be made again is always kept."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct NewTabChatViewWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for NewTabChatViewWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch new tab chat view start screen empty state claude codex terminal toggle"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *ClinchSettings::as_ref(app).new_tab_chat_view;
        render_body_item::<ClinchSettingsPageAction>(
            "Open new tabs in chat view".into(),
            None,
            LocalOnlyIconState::for_setting(
                NewTabChatView::storage_key(),
                NewTabChatView::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::NewTabChatView);
                })
                .finish(),
            Some(
                "New tabs open on a box that starts Claude Code or Codex with your first \
                 message. The toggle at the top of a new tab switches between chat and terminal."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct AutomaticUpdateCheckWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for AutomaticUpdateCheckWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch update updates automatic check hourly github network privacy offline telemetry \
         disable"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *ClinchSettings::as_ref(app).automatic_update_check;
        render_body_item::<ClinchSettingsPageAction>(
            "Check for updates automatically".into(),
            None,
            LocalOnlyIconState::for_setting(
                ClinchAutomaticUpdateCheck::storage_key(),
                ClinchAutomaticUpdateCheck::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::AutomaticUpdateCheck);
                })
                .finish(),
            Some(
                "Ask GitHub at most once an hour whether a signed Clinch update exists. Nothing is \
                 downloaded until you approve it, and no unique identifier or usage data is sent. Turn \
                 this off and Clinch makes no automatic network requests at all — you can still \
                 check on demand from Clinch → Check for Updates…. Setting \
                 CLINCH_NO_UPDATE_CHECK=1 in the environment also turns it off."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct CliAgentPlanLimitsWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for CliAgentPlanLimitsWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude code live plan limits usage keychain anthropic rate limit gauges"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let show_plan_limits = *CliAgentUsageSettings::as_ref(app).show_plan_limits;
        render_body_item::<ClinchSettingsPageAction>(
            "Show Claude Code live plan limits".into(),
            None,
            LocalOnlyIconState::for_setting(
                ShowCliAgentPlanLimits::storage_key(),
                ShowCliAgentPlanLimits::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(show_plan_limits)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::CliAgentPlanLimits);
                })
                .finish(),
            Some(
                "Show live rate-limit gauges in the tab-bar usage widget. When enabled, Clinch \
                 reads Claude Code's OAuth token from the macOS Keychain and queries Anthropic's \
                 usage endpoint, and asks your installed Codex for its limits. This is off by \
                 default."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct ContinueSessionsAfterRestartWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for ContinueSessionsAfterRestartWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude code codex continue running sessions restart update quit resume restore"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *ClinchSettings::as_ref(app).continue_sessions_after_restart;
        render_body_item::<ClinchSettingsPageAction>(
            "Continue running sessions after a restart".into(),
            None,
            LocalOnlyIconState::for_setting(
                ClinchContinueSessionsAfterRestart::storage_key(),
                ClinchContinueSessionsAfterRestart::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(
                        ClinchSettingsPageAction::ContinueSessionsAfterRestart,
                    );
                })
                .finish(),
            Some(
                "When Clinch restarts or updates, Claude Code, Codex and Devin sessions that were \
                 mid-turn are told to continue, and to check before repeating anything with \
                 outside effects. Typing in the pane first cancels it."
                    .into(),
            ),
        )
    }
}

/// The choices for automatic sleep, in hours of idleness. Zero is "Never".
pub(super) const SLEEP_IDLE_HOUR_CHOICES: [u32; 6] = [0, 1, 2, 4, 8, 24];

pub(super) fn sleep_idle_choice_label(hours: u32) -> String {
    match hours {
        0 => "Never".to_owned(),
        1 => "1 hour".to_owned(),
        24 => "1 day".to_owned(),
        hours => format!("{hours} hours"),
    }
}

struct SleepIdleAgentTabsWidget {
    radio_state: RadioButtonStateHandle,
    radio_buttons_states: Vec<MouseStateHandle>,
}

impl Default for SleepIdleAgentTabsWidget {
    fn default() -> Self {
        Self {
            radio_state: Default::default(),
            radio_buttons_states: SLEEP_IDLE_HOUR_CHOICES
                .iter()
                .map(|_| Default::default())
                .collect(),
        }
    }
}

impl SettingsWidget for SleepIdleAgentTabsWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude code codex sleep idle tabs sessions memory wake asleep hours automatic"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let hours = *ClinchSettings::as_ref(app).sleep_idle_agent_tabs_after_hours;
        // A value set by hand in the settings file shows no choice as selected.
        let selected = SLEEP_IDLE_HOUR_CHOICES
            .iter()
            .position(|choice| *choice == hours);
        render_body_item::<ClinchSettingsPageAction>(
            "Put idle sessions to sleep after".into(),
            None,
            LocalOnlyIconState::for_setting(
                ClinchSleepIdleAgentTabsAfterHours::storage_key(),
                ClinchSleepIdleAgentTabsAfterHours::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .radio_buttons(
                    self.radio_buttons_states.clone(),
                    SLEEP_IDLE_HOUR_CHOICES
                        .iter()
                        .map(|hours| RadioButtonItem::text(sleep_idle_choice_label(*hours)))
                        .collect(),
                    self.radio_state.clone(),
                    selected,
                    appearance.ui_font_size(),
                    RadioButtonLayout::Row,
                )
                .on_change(Rc::new(move |ctx, _, index| {
                    if let Some(hours) = index.and_then(|index| SLEEP_IDLE_HOUR_CHOICES.get(index))
                    {
                        ctx.dispatch_typed_action(
                            ClinchSettingsPageAction::SleepIdleAgentTabsAfter(*hours),
                        );
                    }
                }))
                .build()
                .finish(),
            Some(
                "A Claude Code or Codex tab you haven't used for this long stops its agent to                  free memory. The tab stays in the list with a moon, and opening it or sending                  to it picks the conversation up again. A session that is working, waiting on                  you, or on screen never sleeps."
                    .into(),
            ),
        )
    }
}

/// The choices for the memory guard, in GB. Zero is "Off".
pub(super) const MEMORY_GUARD_GB_CHOICES: [u32; 5] = [0, 4, 8, 12, 16];

pub(super) fn memory_guard_choice_label(gb: u32) -> String {
    match gb {
        0 => "Off".to_owned(),
        gb => format!("{gb} GB"),
    }
}

struct MemoryGuardLimitWidget {
    radio_state: RadioButtonStateHandle,
    radio_buttons_states: Vec<MouseStateHandle>,
}

impl Default for MemoryGuardLimitWidget {
    fn default() -> Self {
        Self {
            radio_state: Default::default(),
            radio_buttons_states: MEMORY_GUARD_GB_CHOICES
                .iter()
                .map(|_| Default::default())
                .collect(),
        }
    }
}

impl SettingsWidget for MemoryGuardLimitWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch memory guard limit runaway process kill stop ram freeze crash agent script"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let gb = *ClinchSettings::as_ref(app).memory_guard_limit_gb;
        // A value set by hand in the settings file shows no choice as selected.
        let selected = MEMORY_GUARD_GB_CHOICES
            .iter()
            .position(|choice| *choice == gb);
        render_body_item::<ClinchSettingsPageAction>(
            "Stop a process that uses more memory than".into(),
            None,
            LocalOnlyIconState::for_setting(
                ClinchMemoryGuardLimitGb::storage_key(),
                ClinchMemoryGuardLimitGb::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .radio_buttons(
                    self.radio_buttons_states.clone(),
                    MEMORY_GUARD_GB_CHOICES
                        .iter()
                        .map(|gb| RadioButtonItem::text(memory_guard_choice_label(*gb)))
                        .collect(),
                    self.radio_state.clone(),
                    selected,
                    appearance.ui_font_size(),
                    RadioButtonLayout::Row,
                )
                .on_change(Rc::new(move |ctx, _, index| {
                    if let Some(gb) = index.and_then(|index| MEMORY_GUARD_GB_CHOICES.get(index)) {
                        ctx.dispatch_typed_action(ClinchSettingsPageAction::MemoryGuardLimit(*gb));
                    }
                }))
                .build()
                .finish(),
            Some(
                "Any process started from a Clinch tab, such as a script a Claude Code or Codex \
                 session runs, is stopped once it uses this much memory. Clinch tells you the \
                 first time a program is stopped in a folder, and logs any repeats. Processes \
                 outside Clinch are never touched."
                    .into(),
            ),
        )
    }
}

#[derive(Default)]
struct CliAgentAutoContinueWidget {
    switch_state: SwitchStateHandle,
}

impl SettingsWidget for CliAgentAutoContinueWidget {
    type View = ClinchSettingsPageView;

    fn search_terms(&self) -> &str {
        "clinch claude code codex auto continue rate limit usage limit reset resume"
    }

    fn render(
        &self,
        view: &Self::View,
        appearance: &Appearance,
        app: &AppContext,
    ) -> Box<dyn Element> {
        let enabled = *CliAgentUsageSettings::as_ref(app).auto_continue_on_limit_reset;
        render_body_item::<ClinchSettingsPageAction>(
            "Continue agents when their usage limit resets".into(),
            None,
            LocalOnlyIconState::for_setting(
                CliAgentAutoContinueOnLimitReset::storage_key(),
                CliAgentAutoContinueOnLimitReset::sync_to_cloud(),
                &mut view.local_only_icon_tooltip_states.borrow_mut(),
                app,
            ),
            ToggleState::Enabled,
            appearance,
            appearance
                .ui_builder()
                .switch(self.switch_state.clone())
                .check(enabled)
                .build()
                .on_click(|ctx, _, _| {
                    ctx.dispatch_typed_action(ClinchSettingsPageAction::CliAgentAutoContinue);
                })
                .finish(),
            Some(
                "When a Claude Code or Codex session stops at its usage limit, send \"Continue\" \
                 once the limit resets. Typing in the pane cancels it, and each session's footer \
                 toggle overrides this setting."
                    .into(),
            ),
        )
    }
}

#[cfg(test)]
#[path = "clinch_page_tests.rs"]
mod tests;
