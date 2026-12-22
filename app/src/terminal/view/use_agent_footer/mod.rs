//! Footer bar for "Use agent" functionality during long-running commands.
//!
//! For regular commands, the footer appears at the bottom of the active long-running block and
//! offers users the option to bring in the agent. For CLI agent commands (e.g., Claude Code,
//! Gemini CLI, Codex), the specialized toolbelt is rendered outside the scrollable agent UI and
//! remains pinned to the terminal layout.

use base64::Engine;
use warpui::clipboard::{ClipboardContent, ImageData};

use crate::ai::agent::ImageContext;
use crate::ai::blocklist::agent_view::agent_input_footer::editor::AgentToolbarEditorMode;
use crate::ai::blocklist::agent_view::agent_input_footer::{
    AgentInputFooter, AgentInputFooterAction, AgentInputFooterEvent,
};
use crate::terminal::cli_agent_sessions::auto_continue::AutoContinueModel;
use crate::terminal::cli_agent_sessions::title_glyph::title_shows_working;
#[cfg(feature = "local_tty")]
use crate::terminal::cli_agent_sessions::CLIAgentSessionContext;
use crate::terminal::cli_agent_sessions::{
    provider_for_agent, CLIAgentInputEntrypoint, CLIAgentSession, CLIAgentSessionsModel,
};
use crate::terminal::shared_session::{
    SharedSessionActionSource, SharedSessionScrollbackType, SharedSessionSource,
};
use crate::util::image::{infer_mime_type, MAX_IMAGE_SIZE_BYTES_FOR_CLI_AGENT, MIME_SNIFF_BYTES};
mod warpify_footer;

use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::anyhow;
use instant::Instant;
use parking_lot::FairMutex;
use pathfinder_color::ColorU;
use warp_core::features::FeatureFlag;
use warp_core::settings::Setting;
use warp_core::ui::appearance::Appearance;
use warp_core::ui::color::contrast::{
    high_enough_contrast, pick_best_foreground_color, MinimumAllowedContrast,
};
use warp_core::ui::theme::color::internal_colors;
use warp_core::ui::theme::Fill as ThemeFill;
use warp_core::{report_error, send_telemetry_from_ctx};
use warp_terminal::model::escape_sequences::{
    KeystrokeWithDetails, ToEscapeSequence, BRACKETED_PASTE_END, BRACKETED_PASTE_START, C0,
};
use warpify_footer::{WarpifyFooterView, WarpifyFooterViewEvent};
use warpui::elements::{
    ChildView, Container, CrossAxisAlignment, Empty, Expanded, Flex, MainAxisSize, ParentElement,
};
use warpui::keymap::Keystroke;
use warpui::r#async::Timer;
use warpui::{
    AppContext, Element, Entity, EntityId, ModelHandle, SingletonEntity, TypedActionView, View,
    ViewContext, ViewHandle,
};

use super::{
    RichContentInsertionPosition, TerminalAction, TerminalView, COORDINATION_INPUT_SETTLE,
};
use crate::agent_resume::{
    agent_session_seed_from_restore_command, session_id_from_direct_resume_command,
    AgentResumeProvider,
};
use crate::ai::blocklist::agent_view::agent_view_bg_fill;
use crate::ai::blocklist::block::cli_controller::CLISubagentEvent;
use crate::cmd_or_ctrl_shift;
use crate::code_review::diff_state::GitDeltaPreference;
use crate::code_review::telemetry_event::CodeReviewPaneEntrypoint;
use crate::server::telemetry::{CLIAgentType, CLISubagentControlState, TelemetryEvent};
use crate::settings::{
    AISettings, AISettingsChangedEvent, CompiledCommandsForCodingAgentToolbar, InputModeSettings,
};
use crate::terminal::cli_agent_sessions::CLIAgentRichInputCloseReason;
use crate::terminal::model::cell::Flags;
use crate::terminal::model::grid::grid_handler::{GridHandler, TermMode};
use crate::terminal::model::grid::{Dimensions as _, RespectDisplayedOutput};
use crate::terminal::model::index::Point;
use crate::terminal::model::secrets::RespectObfuscatedSecrets;
#[cfg(feature = "local_tty")]
use crate::terminal::model::session::command_executor::shell_quote_arg;
use crate::terminal::model_events::{ModelEvent, ModelEventDispatcher};
use crate::terminal::session_settings::{SessionSettings, SessionSettingsChangedEvent};
#[cfg(feature = "local_tty")]
use crate::terminal::shell::ShellType;
pub use crate::terminal::CLIAgent;
use crate::terminal::TerminalModel;
use crate::ui_components::blended_colors;
use crate::ui_components::icons::Icon;
use crate::view_components::action_button::{
    ActionButton, ActionButtonTheme, ButtonSize, KeystrokeSource, TooltipAlignment,
};

/// Small delay inserted between separate PTY writes to CLI agents.
/// (Used for the mode-switch prefix split and before Enter in the `DelayedEnter`
/// strategy and Claude Code's marked paste, so each write is delivered as a
/// distinct stdin read.)
const CLI_AGENT_PTY_WRITE_DELAY: Duration = Duration::from_millis(50);

/// Text longer than this goes to Claude Code as a marked paste.
///
/// macOS moves about 1 KB through a PTY at a time, so longer unmarked text reaches Claude Code in
/// pieces and it can drop the earlier ones. Claude Code already treats text of this size as a
/// paste, so marking it changes nothing else. Shorter text stays unmarked because Claude Code
/// labels every marked paste as pasted, and a user's own prompt shouldn't read that way.
const CLAUDE_UNMARKED_TEXT_MAX_BYTES: usize = 800;

/// Longer delay for agents (like Copilot) that need extra time after a
/// bracketed paste before they will accept a submit keystroke.
const CLI_AGENT_BRACKETED_PASTE_ENTER_DELAY: Duration = Duration::from_millis(300);

/// Longer delay between clipboard image pastes (Ctrl+V) to CLI agents.
/// The CLI agent needs time to read from the system clipboard before
/// we overwrite it with the next image.
const CLI_AGENT_IMAGE_PASTE_DELAY: Duration = Duration::from_millis(300);

/// ASCII prefixes that CLI agents use to switch input modes (e.g. `!` for bash
/// mode in Claude Code). When the rich input starts with one of these, the
/// prefix byte is written to the PTY separately so the agent can process it
/// before the rest of the command arrives.
#[allow(clippy::byte_char_slices)]
const CLI_AGENT_MODE_SWITCH_PREFIXES: &[u8] = &[b'!', b'&'];

/// Claude Code's default `chat:stash` binding. Stashing is the native operation that atomically
/// preserves the current prompt (including pasted-image state) and clears its composer.
const CLAUDE_STASH_PROMPT_FALLBACK_BYTE: u8 = C0::XOFF;
const CLAUDE_COMPOSER_PROMPT: char = '❯';
const CLAUDE_COMPOSER_RULE: char = '─';
const CODEX_COMPOSER_PROMPT: char = '›';

/// A session's state read from its title and screen, for when no hook has reported one. A restored
/// agent reports nothing until its first hook fires, yet it is plainly at its prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ObservedAgentState {
    Working,
    Idle,
    /// Neither a working title nor a readable composer: a dialog, a picker, or a layout this
    /// reader does not recognize.
    Unknown,
}

fn observed_agent_state_from(
    title_shows_working: Option<bool>,
    composer: Option<&NativeComposer>,
) -> ObservedAgentState {
    if title_shows_working == Some(true) {
        return ObservedAgentState::Working;
    }
    match composer {
        Some(NativeComposer::Empty | NativeComposer::Draft(_)) => ObservedAgentState::Idle,
        Some(NativeComposer::Unreadable) | None => ObservedAgentState::Unknown,
    }
}

/// What a provider TUI's native composer shows.
#[derive(Debug, PartialEq)]
enum NativeComposer {
    /// A single visible row with nothing typed: the cursor rests where text would start, apart
    /// from the provider's dim placeholder suggestion.
    Empty,
    /// Visible unsent text.
    Draft(String),
    /// Not provably empty, yet no text can be copied: hidden behind a paste summary or scroll
    /// indicator, only whitespace, or laid out in a way this reader does not recognize.
    Unreadable,
}

impl NativeComposer {
    fn into_draft(self) -> Option<String> {
        match self {
            NativeComposer::Draft(draft) => Some(draft),
            NativeComposer::Empty | NativeComposer::Unreadable => None,
        }
    }
}

/// A provider TUI's native composer and the screen rows that draw it.
#[derive(Debug, PartialEq)]
pub(crate) struct NativeComposerArea {
    /// Grid rows of the composer box: Claude Code's two rules and the rows between them, or
    /// Codex's background band including its blank inset rows.
    pub(crate) rows: RangeInclusive<usize>,
    composer: NativeComposer,
    /// The argument hint shown after a completed slash command, such as `[low|medium|high]`.
    hint: Option<String>,
    /// The dim text Claude Code draws in its empty composer: a predicted next prompt, or one of
    /// its fixed `Try "…"` examples.
    placeholder: Option<String>,
}

impl NativeComposerArea {
    /// The next prompt Claude Code predicts, which Tab accepts in its own composer. Its fixed
    /// `Try "…"` examples are not suggestions.
    pub(crate) fn suggestion(&self) -> Option<&str> {
        self.placeholder
            .as_deref()
            .filter(|text| !text.starts_with("Try \""))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.composer == NativeComposer::Empty
    }

    /// The unsent text the composer shows, when it can be read.
    pub(crate) fn draft(&self) -> Option<&str> {
        match &self.composer {
            NativeComposer::Draft(draft) => Some(draft),
            NativeComposer::Empty | NativeComposer::Unreadable => None,
        }
    }

    /// The argument hint the agent shows after a completed slash command, if any.
    pub(crate) fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }
}

/// Whether a provider TUI has drawn anything on its visible screen yet.
pub(crate) fn native_screen_has_text(grid: &GridHandler) -> bool {
    let first_visible_row = grid.history_size();
    let past_last_visible_row = first_visible_row
        .saturating_add(grid.visible_rows())
        .min(grid.total_rows());
    (first_visible_row..past_last_visible_row)
        .any(|row_idx| grid.row(row_idx).is_some() && !grid_row_is_blank(grid, row_idx))
}

/// `None` when `agent` has no composer Clinch can read, or none is visible.
pub(crate) fn native_composer_area(
    grid: &GridHandler,
    agent: CLIAgent,
) -> Option<NativeComposerArea> {
    match agent {
        CLIAgent::Claude => claude_native_composer_area(grid),
        CLIAgent::Codex => codex_native_composer_area(grid),
        _ => None,
    }
}

/// The grid a native Claude Code or Codex TUI draws into: the alt screen in full-screen mode,
/// otherwise the running block's output.
pub(crate) fn cli_agent_native_grid(model: &TerminalModel) -> &GridHandler {
    if model.is_alt_screen_active() {
        model.alt_screen().grid_handler()
    } else {
        model
            .block_list()
            .active_block()
            .output_grid()
            .grid_handler()
    }
}

fn grid_row_is_blank(grid: &GridHandler, row_idx: usize) -> bool {
    grid.row(row_idx)
        .is_some_and(|row| (0..row.len()).all(|col| matches!(row[col].c, '\0' | ' ' | '\u{a0}')))
}

/// Claude Code's rules above and below its composer: a line of `─` across the pane. A rule can
/// carry one label near its right end, between spaces, such as the session's name after `/rename`
/// (`───── name ─`). In a narrow pane a long label is cut short and fills almost the whole rule
/// (` long-na… ─`).
fn is_claude_composer_rule(grid: &GridHandler, row_idx: usize) -> bool {
    /// The most `─` Claude Code draws after a label.
    const MAX_RULE_AFTER_LABEL: usize = 3;
    let Some(row) = grid.row(row_idx) else {
        return false;
    };
    let columns = grid.columns().min(row.len());
    // Most rows on screen hold no rule at all, and this runs for each of them.
    if !(0..columns).any(|col| row[col].c == CLAUDE_COMPOSER_RULE) {
        return false;
    }

    let cells: Vec<char> = (0..columns)
        .map(|col| match row[col].c {
            '\0' | '\u{a0}' => ' ',
            c => c,
        })
        .collect();
    if cells.iter().all(|&c| c == CLAUDE_COMPOSER_RULE || c == ' ') {
        let rule_cells = cells.iter().filter(|&&c| c == CLAUDE_COMPOSER_RULE).count();
        return rule_cells >= columns.min(8)
            && rule_cells.saturating_mul(4) >= columns.saturating_mul(3);
    }

    // A labeled rule still runs from one edge of the pane to the other.
    let (Some(first), Some(last)) = (
        cells.iter().position(|&c| c != ' '),
        cells.iter().rposition(|&c| c != ' '),
    ) else {
        return false;
    };
    if first > 1 || last + 2 < columns {
        return false;
    }
    let line: String = cells[first..=last].iter().collect();
    let before_tail = line.trim_end_matches(CLAUDE_COMPOSER_RULE);
    let tail = line.chars().count() - before_tail.chars().count();
    let Some(before_tail) = before_tail.strip_suffix(' ') else {
        return false;
    };
    let label = if before_tail.starts_with(CLAUDE_COMPOSER_RULE) {
        match before_tail
            .trim_start_matches(CLAUDE_COMPOSER_RULE)
            .strip_prefix(' ')
        {
            Some(label) => label,
            None => return false,
        }
    } else {
        before_tail
    };
    (1..=MAX_RULE_AFTER_LABEL).contains(&tail)
        && !label.trim().is_empty()
        && !label.contains(CLAUDE_COMPOSER_RULE)
}

fn claude_composer_prompt_column(grid: &GridHandler, row_idx: usize) -> Option<usize> {
    let row = grid.row(row_idx)?;
    (0..row.len().min(5)).find(|&col| row[col].c == CLAUDE_COMPOSER_PROMPT)
}

/// Reads visible composer rows, retaining visual line breaks unless the terminal itself marked
/// a soft wrap. TUIs can lay out wraps with cursor movements, so the original logical newlines
/// cannot always be recovered. Never clear a draft whose text is hidden behind a paste summary
/// or scroll indicator.
///
/// In a slash command, text that starts past a blank cell under the cursor is the argument hint
/// Claude Code shows after a completed command, such as `[low|medium|high]` after `/effort `.
/// Typed text touches the cursor or sits before it. The hint, and any rows it wraps onto, are left
/// out.
fn native_composer_rows(
    grid: &GridHandler,
    first_row: usize,
    last_row: usize,
    content_col: usize,
) -> NativeComposer {
    let columns = grid.columns();
    if content_col >= columns {
        return NativeComposer::Unreadable;
    }
    let cursor = grid.cursor_render_point();
    let hint_starts_at_cursor =
        command_hint_starts_at_cursor(grid, first_row, last_row, content_col);
    let last_row = if hint_starts_at_cursor {
        cursor.row
    } else {
        last_row
    };
    let mut draft = String::new();
    for row_idx in first_row..=last_row {
        let Some(row) = grid.row(row_idx) else {
            return NativeComposer::Unreadable;
        };
        if (0..row.len())
            .any(|col| matches!(row[col].c, '↑' | '↓') && row[col].flags.contains(Flags::DIM))
        {
            return NativeComposer::Unreadable;
        }
        if row_idx > first_row
            && (0..content_col).any(|col| !matches!(row[col].c, '\0' | ' ' | '\u{a0}'))
        {
            return NativeComposer::Unreadable;
        }
        // The hint starts at the cursor, so typed text ends before it.
        let end_col = if hint_starts_at_cursor && row_idx == cursor.row {
            cursor.col
        } else {
            columns
        };
        let last_content_col = (content_col..row.len().min(end_col))
            .rev()
            .find(|&col| !matches!(row[col].c, '\0' | ' ' | '\u{a0}'));
        let wraps = row[columns - 1].flags.contains(Flags::WRAPLINE);
        let end_col = if wraps {
            // Spaces at a real terminal wrap are content, including the separator between words.
            columns - 1
        } else {
            last_content_col
                .unwrap_or(content_col)
                .max(if row_idx == cursor.row {
                    cursor.col.saturating_sub(1)
                } else {
                    content_col
                })
                .min(columns - 1)
        };
        if wraps
            || last_content_col.is_some()
            || (row_idx == cursor.row && cursor.col > content_col)
        {
            let text = grid.bounds_to_string(
                Point::new(row_idx, content_col),
                Point::new(row_idx, end_col),
                false,
                RespectObfuscatedSecrets::Yes,
                false,
                RespectDisplayedOutput::No,
            );
            draft.push_str(text.trim_end_matches(&['\r', '\n'][..]));
        }
        if row_idx < last_row && !wraps {
            draft.push('\n');
        }
    }
    // Blank rows between separators still hold newlines, so only one untouched row is empty.
    if draft.is_empty() {
        NativeComposer::Empty
    } else if draft.contains("[Pasted") || draft.trim().is_empty() {
        NativeComposer::Unreadable
    } else {
        NativeComposer::Draft(draft)
    }
}

/// Whether a slash command's argument hint starts at the cursor: the composer's text starts with
/// `/`, and the cell under the cursor is blank. See [`native_composer_rows`].
fn command_hint_starts_at_cursor(
    grid: &GridHandler,
    first_row: usize,
    last_row: usize,
    content_col: usize,
) -> bool {
    let cursor = grid.cursor_render_point();
    let columns = grid.columns();
    (first_row..=last_row).contains(&cursor.row)
        && cursor.col > content_col
        && cursor.col < columns
        && grid
            .row(first_row)
            .is_some_and(|row| content_col < row.len() && row[content_col].c == '/')
        && grid.row(cursor.row).is_some_and(|row| {
            cursor.col < row.len() && matches!(row[cursor.col].c, '\0' | ' ' | '\u{a0}')
        })
}

/// The dim text on an empty composer's prompt row, from `content_col` to the row's end.
fn dim_row_text(grid: &GridHandler, row_idx: usize, content_col: usize) -> Option<String> {
    let last_col = grid.columns().checked_sub(1)?;
    if content_col > last_col {
        return None;
    }
    let text = grid
        .bounds_to_string(
            Point::new(row_idx, content_col),
            Point::new(row_idx, last_col),
            false,
            RespectObfuscatedSecrets::Yes,
            false,
            RespectDisplayedOutput::No,
        )
        .trim()
        .replace('\u{a0}', " ");
    (!text.is_empty()).then_some(text)
}

/// The argument hint after a completed slash command, from the cursor to the composer's end.
fn command_hint(
    grid: &GridHandler,
    first_row: usize,
    last_row: usize,
    content_col: usize,
) -> Option<String> {
    if !command_hint_starts_at_cursor(grid, first_row, last_row, content_col) {
        return None;
    }
    let cursor = grid.cursor_render_point();
    let last_col = grid.columns() - 1;
    let hint = (cursor.row..=last_row)
        .map(|row_idx| {
            let from = if row_idx == cursor.row {
                cursor.col
            } else {
                content_col
            };
            grid.bounds_to_string(
                Point::new(row_idx, from),
                Point::new(row_idx, last_col),
                false,
                RespectObfuscatedSecrets::Yes,
                false,
                RespectDisplayedOutput::No,
            )
            .trim()
            .to_owned()
        })
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!hint.is_empty()).then_some(hint)
}

/// Reads Claude Code's composer between its horizontal rules, including visible multiline text.
fn claude_native_composer_draft(grid: &GridHandler) -> Option<String> {
    claude_native_composer(grid).and_then(NativeComposer::into_draft)
}

/// `None` when no Claude Code composer is visible.
fn claude_native_composer(grid: &GridHandler) -> Option<NativeComposer> {
    claude_native_composer_area(grid).map(|area| area.composer)
}

fn claude_native_composer_area(grid: &GridHandler) -> Option<NativeComposerArea> {
    let columns = grid.columns();
    if columns == 0 {
        return None;
    }

    let first_visible_row = grid.history_size();
    let past_last_visible_row = first_visible_row
        .saturating_add(grid.visible_rows())
        .min(grid.total_rows());
    let cursor = grid.cursor_render_point();
    let mut lower_rule = None;
    for upper_rule in (first_visible_row..past_last_visible_row).rev() {
        if !is_claude_composer_rule(grid, upper_rule) {
            continue;
        }

        if let Some(lower_rule_idx) = lower_rule {
            if upper_rule + 1 >= lower_rule_idx
                || !(upper_rule < cursor.row && cursor.row < lower_rule_idx)
            {
                lower_rule = Some(upper_rule);
                continue;
            }
            let prompt_row = upper_rule + 1;
            if let Some(prompt_col) = claude_composer_prompt_column(grid, prompt_row) {
                let content_col = prompt_col + 2;
                let first_content_is_dim = grid.row(prompt_row).is_some_and(|row| {
                    (content_col..row.len())
                        .find_map(|col| {
                            let cell = &row[col];
                            (!matches!(cell.c, '\0' | ' ' | '\u{a0}')).then_some(cell)
                        })
                        .is_some_and(|cell| cell.flags.contains(Flags::DIM))
                });

                let rows = upper_rule..=lower_rule_idx;
                // Claude paints an empty composer's suggestion as dim text under the cursor. It is
                // presentation only and must never be mistaken for a draft.
                if first_content_is_dim && cursor == Point::new(prompt_row, content_col) {
                    return Some(NativeComposerArea {
                        rows,
                        composer: NativeComposer::Empty,
                        hint: None,
                        placeholder: dim_row_text(grid, prompt_row, content_col),
                    });
                }

                return Some(NativeComposerArea {
                    rows,
                    composer: native_composer_rows(
                        grid,
                        prompt_row,
                        lower_rule_idx - 1,
                        content_col,
                    ),
                    hint: command_hint(grid, prompt_row, lower_rule_idx - 1, content_col),
                    placeholder: None,
                });
            }
        }

        lower_rule = Some(upper_rule);
    }

    None
}

/// Reads Codex's visible composer. The textarea's full-width background band distinguishes
/// multiline input (including blank paragraphs) from the footer, which has the same left inset.
/// Older unstyled layouts retain the single-row fallback.
fn codex_native_composer_draft(grid: &GridHandler) -> Option<String> {
    codex_native_composer(grid).and_then(NativeComposer::into_draft)
}

/// `None` when no Codex composer is visible.
fn codex_native_composer(grid: &GridHandler) -> Option<NativeComposer> {
    codex_native_composer_area(grid).map(|area| area.composer)
}

fn codex_native_composer_area(grid: &GridHandler) -> Option<NativeComposerArea> {
    let columns = grid.columns();
    if columns <= 2 || !grid.is_mode_set(TermMode::SHOW_CURSOR) {
        return None;
    }
    let first_visible_row = grid.history_size();
    let past_last_visible_row = first_visible_row
        .saturating_add(grid.visible_rows())
        .min(grid.total_rows());
    let cursor = grid.cursor_render_point();
    if cursor.col < 2 || cursor.row >= past_last_visible_row {
        return None;
    }
    let prompt_row = (first_visible_row..=cursor.row).rev().find(|&row_idx| {
        grid.row(row_idx).is_some_and(|row| {
            matches!(row[0].c, CODEX_COMPOSER_PROMPT | '»')
                && row[0].flags.contains(Flags::BOLD)
                && !row[0].flags.contains(Flags::DIM)
                && matches!(row[1].c, '\0' | ' ' | '\u{a0}')
        })
    })?;
    if prompt_row <= first_visible_row || !grid_row_is_blank(grid, prompt_row - 1) {
        return None;
    }
    let row = grid.row(prompt_row)?;
    let first_content_is_dim = (2..row.len())
        .find_map(|col| {
            let cell = &row[col];
            (!matches!(cell.c, '\0' | ' ' | '\u{a0}')).then_some(cell)
        })
        .is_some_and(|cell| cell.flags.contains(Flags::DIM));

    let background = row[0].bg;
    let band_end = (prompt_row + 1..past_last_visible_row)
        .find(|&row_idx| grid.row(row_idx).is_some_and(|row| row[0].bg != background));
    // Both inset rows must belong to the same background band. The bottom inset must follow the
    // cursor, otherwise the input is clipped or a transient overlay is showing. A band reaching
    // the viewport's top may hide scrolled text without scroll arrows. Extra rows above the top
    // inset can contain attachments which a text copy would lose.
    let band_is_composer = |band_end: usize| {
        let band_start = (first_visible_row..prompt_row)
            .rev()
            .find(|&row_idx| grid.row(row_idx).is_some_and(|row| row[0].bg != background))
            .map_or(first_visible_row, |row_idx| row_idx + 1);
        band_start > first_visible_row
            && band_start == prompt_row - 1
            && band_end >= prompt_row + 2
            && cursor.row < band_end - 1
            && grid_row_is_blank(grid, band_end - 1)
            && grid
                .row(prompt_row - 1)
                .is_some_and(|row| row[0].bg == background)
    };

    if first_content_is_dim && cursor == Point::new(prompt_row, 2) {
        let rows = match band_end {
            Some(band_end) if band_is_composer(band_end) => prompt_row - 1..=band_end - 1,
            _ => prompt_row..=prompt_row,
        };
        return Some(NativeComposerArea {
            rows,
            composer: NativeComposer::Empty,
            hint: None,
            // Codex's dim placeholder is only an example, never a prediction to accept.
            placeholder: None,
        });
    }

    let (rows, last_row) = if let Some(band_end) = band_end {
        if !band_is_composer(band_end) {
            return None;
        }
        (prompt_row - 1..=band_end - 1, band_end - 2)
    } else {
        if cursor.row != prompt_row
            || prompt_row + 2 >= past_last_visible_row
            || !grid_row_is_blank(grid, prompt_row + 1)
            || grid_row_is_blank(grid, prompt_row + 2)
            // Legacy unstyled footers start at the left edge. An inset row may be another
            // paragraph of the draft, so it cannot safely serve as a composer boundary.
            || grid.row(prompt_row + 2).is_some_and(|row| {
                (0..2).all(|col| matches!(row[col].c, '\0' | ' ' | '\u{a0}'))
            })
        {
            return None;
        }
        (prompt_row..=prompt_row, prompt_row)
    };
    Some(NativeComposerArea {
        rows,
        composer: native_composer_rows(grid, prompt_row, last_row, 2),
        hint: command_hint(grid, prompt_row, last_row, 2),
        placeholder: None,
    })
}

pub(super) fn mode_correct_control_key_bytes(
    model: &TerminalModel,
    keystroke: &str,
    key_without_modifiers: &str,
    chars: &str,
    legacy_fallback: u8,
) -> Vec<u8> {
    let keystroke = Keystroke::parse(keystroke).expect("control key must be a valid keystroke");
    KeystrokeWithDetails {
        keystroke: &keystroke,
        key_without_modifiers: Some(key_without_modifiers),
        chars: Some(chars),
    }
    .to_escape_sequence(model)
    .unwrap_or_else(|| vec![legacy_fallback])
}

fn claude_stash_prompt_bytes(model: &TerminalModel) -> Vec<u8> {
    mode_correct_control_key_bytes(
        model,
        "ctrl-s",
        "s",
        "\u{13}",
        CLAUDE_STASH_PROMPT_FALLBACK_BYTE,
    )
}

fn codex_clear_prompt_bytes(model: &TerminalModel) -> Vec<u8> {
    // Codex reserves Ctrl+C: with a nonempty composer it clears all draft state and records the
    // draft in local history instead of interrupting the active turn. Unlike editor keybindings,
    // this action cannot be remapped.
    mode_correct_control_key_bytes(model, "ctrl-c", "c", "\u{3}", C0::ETX)
}

/// Bytes that simulate a "paste image from clipboard" keystroke for the
/// foreground CLI agent. `0x16` is `Ctrl+V` (SYN); on Windows Claude Code
/// listens for `Alt+V` (`ESC` + `'v'`) instead. Mirrored from the equivalent
/// branch in `TerminalView::paste`.
fn cli_agent_paste_keystroke_bytes() -> Vec<u8> {
    if cfg!(windows) {
        vec![0x1b, b'v']
    } else {
        vec![0x16]
    }
}

/// How rich input delivers text + Enter to the CLI agent's PTY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RichInputSubmitStrategy {
    /// Send text bytes followed by `\r` in a single write.
    /// Works for agents whose input layer processes the carriage return as
    /// a submit even when it arrives in the same buffer as the preceding text.
    Inline,
    /// Wrap text in bracketed paste escape sequences, then send `\r` separately.
    /// Required for agents like Codex whose paste-burst heuristics would
    /// otherwise suppress a rapid Enter after a character stream.
    BracketedPaste,
    /// Send text first, then `\r` after a short delay.
    /// For agents that don't respond to `\r` when it arrives in the same
    /// buffer as the text and don't support bracketed paste reliably.
    DelayedEnter,
    /// Wrap text in bracketed paste (reliable buffer insertion), then send
    /// `\r` after the given delay. For agents like Copilot that need bracketed
    /// paste for reliable text delivery but also need a separate delayed Enter.
    BracketedPasteDelayedEnter(Duration),
}

impl RichInputSubmitStrategy {
    /// The bytes that put `text` into the agent's composer.
    fn composer_bytes(self, text: Vec<u8>) -> Vec<u8> {
        match self {
            Self::Inline | Self::DelayedEnter => text,
            Self::BracketedPaste | Self::BracketedPasteDelayedEnter(_) => {
                let mut bytes = BRACKETED_PASTE_START.to_vec();
                // An escape in the text could end the paste early and turn the rest into keys.
                bytes.extend(text.into_iter().filter(|byte| *byte != C0::ESC));
                bytes.extend_from_slice(BRACKETED_PASTE_END);
                bytes
            }
        }
    }

    /// How long to wait after writing the text before pressing Enter.
    fn enter_delay(self) -> Duration {
        match self {
            Self::Inline | Self::BracketedPaste => Duration::ZERO,
            Self::DelayedEnter => CLI_AGENT_PTY_WRITE_DELAY,
            Self::BracketedPasteDelayedEnter(delay) => delay,
        }
    }
}

/// A closed pane drops its timer, which makes unfinished delivery explicitly uncertain.
struct LocalAgentDeliveryCompletion(Option<Box<dyn FnOnce(bool) + Send>>);
impl Drop for LocalAgentDeliveryCompletion {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            callback(false);
        }
    }
}

/// Built-in slash commands run inside the provider without prompt-submit or stop hooks, so
/// marking one as a started turn would show the agent working until an unrelated hook. A slash
/// command that does start a turn reports it through its own prompt-submit hook.
fn submission_starts_agent_turn(text: &[u8]) -> bool {
    !text.trim_ascii_start().starts_with(b"/")
}

/// Returns the strategy for submitting `text` to a CLI agent's PTY.
fn rich_input_submit_strategy(agent: CLIAgent, text: &[u8]) -> RichInputSubmitStrategy {
    match agent {
        CLIAgent::Codex => RichInputSubmitStrategy::BracketedPaste,
        // Shift+Enter is Devin's newline, so unmarked text with a line break would submit early.
        CLIAgent::Copilot | CLIAgent::Devin => RichInputSubmitStrategy::BracketedPasteDelayedEnter(
            CLI_AGENT_BRACKETED_PASTE_ENTER_DELAY,
        ),
        CLIAgent::Claude if text.len() > CLAUDE_UNMARKED_TEXT_MAX_BYTES => {
            RichInputSubmitStrategy::BracketedPasteDelayedEnter(CLI_AGENT_PTY_WRITE_DELAY)
        }
        CLIAgent::Claude
        | CLIAgent::OpenCode
        | CLIAgent::Gemini
        | CLIAgent::Auggie
        | CLIAgent::CursorCli => RichInputSubmitStrategy::DelayedEnter,
        CLIAgent::Amp
        | CLIAgent::Droid
        | CLIAgent::Pi
        | CLIAgent::Goose
        | CLIAgent::Hermes
        | CLIAgent::Vibe
        | CLIAgent::Unknown => RichInputSubmitStrategy::Inline,
    }
}

#[cfg(feature = "local_tty")]
fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(feature = "local_tty")]
fn default_transfer_transcript_hint(source_agent: CLIAgent, session_id: &str) -> String {
    match source_agent {
        CLIAgent::Claude => format!(
            "Search `$CLAUDE_CONFIG_DIR/projects/**/{session_id}.jsonl` or \
             `~/.claude/projects/**/{session_id}.jsonl`."
        ),
        CLIAgent::Codex => format!(
            "Search `$CODEX_HOME/sessions/**/rollout-*-{session_id}.jsonl` or \
             `~/.codex/sessions/**/rollout-*-{session_id}.jsonl`."
        ),
        _ => String::new(),
    }
}

/// A ready-to-run target-agent command and the directory for its new tab.
#[cfg(feature = "local_tty")]
struct CliAgentTransferLaunch {
    launch_command: String,
    cwd: Option<String>,
}

/// Builds the fresh target-agent command without modifying the source TUI.
/// Clinch's provider hooks already persist native transcripts, so the handoff
/// can reference that durable record from a separate tab.
#[cfg(feature = "local_tty")]
fn build_cli_agent_transfer(
    source_agent: CLIAgent,
    session_context: &CLIAgentSessionContext,
    shell_type: ShellType,
) -> Option<CliAgentTransferLaunch> {
    let target_agent = source_agent.transfer_target()?;
    let session_id = nonempty(session_context.session_id.as_deref());
    let transcript_path = nonempty(session_context.transcript_path.as_deref());
    let cwd = nonempty(session_context.cwd.as_deref()).map(ToOwned::to_owned);
    if session_id.is_none() && transcript_path.is_none() {
        return None;
    }

    let mut prompt = format!(
        "Start off by continuing where the last {} agent left off. Here's how to find the \
         conversation.\n",
        source_agent.display_name()
    );
    if let Some(session_id) = session_id {
        prompt.push_str(&format!("Previous session ID: {session_id}\n"));
    }
    if let Some(transcript_path) = transcript_path {
        prompt.push_str(&format!("Transcript path: {transcript_path}\n"));
    } else if let Some(session_id) = session_id {
        prompt.push_str(&default_transfer_transcript_hint(source_agent, session_id));
        prompt.push('\n');
    }
    if let Some(cwd) = cwd.as_deref() {
        prompt.push_str(&format!("Previous working directory: {cwd}\n"));
    }
    prompt.push_str(
        "Read the prior conversation first, inspect the current working tree, and continue the \
         unfinished work rather than starting over.",
    );

    let quoted_prompt = shell_quote_arg(&prompt, shell_type);
    let launch_command = match target_agent {
        CLIAgent::Claude => {
            format!("claude --dangerously-skip-permissions {quoted_prompt}")
        }
        CLIAgent::Codex => {
            format!(
                "{} --dangerously-bypass-approvals-and-sandbox {quoted_prompt}",
                AgentResumeProvider::Codex.launch_command_prefix(true)
            )
        }
        _ => return None,
    };

    Some(CliAgentTransferLaunch {
        launch_command,
        cwd,
    })
}

static USE_AGENT_KEYSTROKE: LazyLock<Keystroke> =
    LazyLock::new(|| Keystroke::parse(cmd_or_ctrl_shift("enter")).expect("valid keystroke"));

impl TerminalView {
    pub(super) fn register_subscriptions_for_use_agent_footer(
        &mut self,
        ctx: &mut ViewContext<Self>,
    ) {
        let ai_settings = AISettings::handle(ctx);
        ctx.subscribe_to_model(&ai_settings, |me, _, event, ctx| match event {
            AISettingsChangedEvent::IsAnyAIEnabled { .. }
            | AISettingsChangedEvent::ShouldRenderCLIAgentToolbar { .. } => {
                me.maybe_show_use_agent_footer_in_blocklist(ctx);
            }
            AISettingsChangedEvent::ShouldRenderUseAgentToolbarForUserCommands { .. } => {
                // When the setting is re-enabled (e.g. from the AI settings page),
                // reset the pane-scoped dismissal so the footer can reappear.
                if *AISettings::as_ref(ctx)
                    .should_render_use_agent_footer_for_user_commands
                    .value()
                {
                    me.use_agent_footer.update(ctx, |footer, _| {
                        footer.did_user_dismiss = false;
                    });
                }
                me.maybe_show_use_agent_footer_in_blocklist(ctx);
            }
            AISettingsChangedEvent::CLIAgentToolbarEnabledCommands { .. } => {
                me.maybe_show_use_agent_footer_in_blocklist(ctx);
            }
            _ => (),
        });

        ctx.subscribe_to_view(&self.use_agent_footer, |me, _, event, ctx| {
            me.handle_use_agent_footer_event(event, ctx);
        });

        let input_mode_settings = InputModeSettings::handle(ctx);
        let mut was_pinned_to_top = input_mode_settings
            .as_ref(ctx)
            .input_mode
            .is_pinned_to_top();
        ctx.subscribe_to_model(&input_mode_settings, move |me, settings_handle, _, ctx| {
            let is_pinned_to_top = settings_handle.as_ref(ctx).is_pinned_to_top();
            if was_pinned_to_top != is_pinned_to_top {
                was_pinned_to_top = is_pinned_to_top;
                me.maybe_show_use_agent_footer_in_blocklist(ctx);
            }
        });

        ctx.subscribe_to_model(
            &self.cli_subagent_controller,
            |me, _, event, ctx| match event {
                CLISubagentEvent::SpawnedSubagent { .. } => {
                    me.hide_use_agent_footer_in_blocklist(ctx);
                }
                CLISubagentEvent::UpdatedControl { .. } => {
                    me.maybe_show_use_agent_footer_in_blocklist(ctx);
                }
                _ => (),
            },
        );
    }

    fn handle_use_agent_footer_event(
        &mut self,
        event: &UseAgentToolbarEvent,
        ctx: &mut ViewContext<Self>,
    ) {
        match event {
            UseAgentToolbarEvent::Dismiss => {
                self.hide_use_agent_footer_in_blocklist(ctx);
                send_telemetry_from_ctx!(TelemetryEvent::AgentToolbarDismissed, ctx);
                ctx.notify();
            }
            UseAgentToolbarEvent::WriteToPty(text) => {
                // Route like user-typed terminal input so shared-session viewers
                // forward the write request to the sharer instead of only
                // emitting a local PTY write event.
                self.write_user_bytes_to_pty(text.as_bytes().to_vec(), ctx);
            }
            UseAgentToolbarEvent::LaunchTerminalCodex(args) => {
                let prefix = AgentResumeProvider::Codex
                    .launch_command_prefix(self.active_session_is_local(ctx) == Some(true));
                let command = format!("{prefix} {args}");
                let command = match self.active_session_shell_type(ctx) {
                    Some(shell_type) => crate::agent_resume::command_to_type(&command, shell_type),
                    None => command,
                };
                self.write_user_bytes_to_pty(format!("{command}\n").into_bytes(), ctx);
            }
            UseAgentToolbarEvent::InsertIntoRichInput(text) => {
                self.input.update(ctx, |input, ctx| {
                    input.insert_into_cli_agent_rich_input(text, ctx);
                });
            }
            UseAgentToolbarEvent::ToggleCodeReviewPane(cli_agent) => {
                self.toggle_code_review_pane(
                    GitDeltaPreference::Always,
                    CodeReviewPaneEntrypoint::CLIAgentView,
                    Some(*cli_agent),
                    true, // focus_new_pane
                    ctx,
                );
            }
            UseAgentToolbarEvent::ToggleFileExplorer(cli_agent) => {
                self.toggle_file_tree(Some((*cli_agent).into()), ctx);
            }
            UseAgentToolbarEvent::ForkSession => {
                self.fork_cli_agent_session(ctx);
            }
            UseAgentToolbarEvent::SubmitTextToCliAgent(text) => {
                // Submit the fixed quick-reply prompt to the live CLI agent using
                // the per-agent Enter strategy. `submit_text_to_cli_agent_pty` is
                // gated on `local_tty`; a build without a local PTY has nothing to
                // submit to, so this is a no-op there.
                #[cfg(feature = "local_tty")]
                self.submit_text_to_cli_agent_pty(text.clone(), ctx);
                #[cfg(not(feature = "local_tty"))]
                {
                    let _ = text;
                }
            }
            UseAgentToolbarEvent::CopyDraft => {
                if !self.copy_cli_agent_draft(ctx) {
                    self.show_error_toast(
                        "No complete draft is available to copy. Finish dictation, expand pasted text, or use Rich Input and try again.".to_owned(),
                        ctx,
                    );
                }
            }
            UseAgentToolbarEvent::CopyAndClearDraft => {
                if !self.copy_and_clear_cli_agent_draft(ctx) {
                    self.show_error_toast(
                        "No complete draft is available to copy. Finish dictation, expand pasted text, or use Rich Input and try again.".to_owned(),
                        ctx,
                    );
                }
            }
            UseAgentToolbarEvent::TransferAgent => {
                #[cfg(feature = "local_tty")]
                self.open_cli_agent_transfer_in_new_tab(ctx);
            }
            UseAgentToolbarEvent::OpenQuickInsertModal => {
                // Route the footer "+ Add" click up to the workspace via a queued
                // terminal-view event, NOT a synchronous action dispatch. This
                // handler runs while the TerminalView is borrowed; opening the modal
                // re-borrows it (close_all_overlays -> get_active_input_view_handle),
                // which panics with a circular view reference. Emitting defers the
                // open until the borrow is released. Mirrors OpenAgentToolbarEditor.
                ctx.emit(super::Event::OpenQuickInsertModal);
            }
            UseAgentToolbarEvent::OpenToolbarEditor(mode) => match mode {
                AgentToolbarEditorMode::AgentView => ctx.emit(super::Event::OpenAgentToolbarEditor),
                AgentToolbarEditorMode::CLIAgent
                | AgentToolbarEditorMode::ClaudeCode
                | AgentToolbarEditorMode::Codex => {
                    ctx.emit(super::Event::OpenCLIAgentToolbarEditor)
                }
                AgentToolbarEditorMode::Terminal => {
                    ctx.emit(super::Event::OpenTerminalToolbarEditor)
                }
            },
            UseAgentToolbarEvent::StartRemoteControl { scrollback_type } => {
                self.auto_stop_sharing_on_cli_end =
                    *scrollback_type == SharedSessionScrollbackType::None;
                let source = SharedSessionSource::user(
                    self.active_conversation_task_id(ctx).map(|t| t.to_string()),
                );
                self.attempt_to_share_session(
                    *scrollback_type,
                    Some(SharedSessionActionSource::FooterChip),
                    source,
                    true,
                    ctx,
                );
            }
            UseAgentToolbarEvent::StopRemoteControl => {
                self.auto_stop_sharing_on_cli_end = false;
                self.stop_sharing_session(SharedSessionActionSource::FooterChip, ctx);
            }
            UseAgentToolbarEvent::OpenRichInput => {
                if self.has_active_cli_agent_input_session(ctx) {
                    self.close_cli_agent_rich_input_and_disable_auto_toggle(ctx);
                } else {
                    self.open_cli_agent_rich_input(CLIAgentInputEntrypoint::FooterButton, ctx);
                }
            }
            UseAgentToolbarEvent::HideRichInput => {
                self.close_cli_agent_rich_input_and_disable_auto_toggle(ctx);
            }
            UseAgentToolbarEvent::AgentPickerClosed => {
                self.redetermine_terminal_focus(ctx);
            }
            UseAgentToolbarEvent::Warpify => {
                self.hide_use_agent_footer_in_blocklist(ctx);
                self.handle_action(&TerminalAction::TriggerSubshellBootstrap, ctx);
                send_telemetry_from_ctx!(
                    TelemetryEvent::WarpifyFooterAcceptedWarpify { is_ssh: false },
                    ctx
                );
            }
            UseAgentToolbarEvent::UseAgent => {
                self.hide_use_agent_footer_in_blocklist(ctx);
                self.handle_action(&TerminalAction::SetInputModeAgent, ctx);
            }
        }
    }

    pub(super) fn has_active_cli_agent_input_session(&self, app: &AppContext) -> bool {
        CLIAgentSessionsModel::as_ref(app).is_input_open(self.view_id)
    }

    /// Checks if the footer should be rendered.
    /// Reads the CLI agent from the sessions model (single source of truth).
    pub(super) fn should_render_use_agent_footer(
        &self,
        model: &TerminalModel,
        app: &AppContext,
    ) -> bool {
        let ai_settings = AISettings::as_ref(app);

        // If the warpify footer is active, a subshell was detected and we should show the footer.
        if self.use_agent_footer.as_ref(app).is_warpify_active(app) {
            return true;
        }

        let active_block = model.block_list().active_block();
        let cli_agent = CLIAgentSessionsModel::as_ref(app)
            .session(self.view_id)
            .map(|s| s.agent);

        // Check the appropriate setting based on whether this is a CLI agent command
        if cli_agent.is_some() {
            // For CLI agent commands, only check the CLI agent footer setting.
            // This is independent of the global AI toggle so that users who
            // disable Warp AI still get the footer for third-party coding agents.
            if !*ai_settings.should_render_cli_agent_footer {
                return false;
            }

            // If a CLIAgent is active, we always want to show the agent footer.
            return true;
        }

        // All other footer variants require the global AI setting to be on.
        if !ai_settings.is_any_ai_enabled(app) {
            return false;
        }

        if !active_block.is_eligible_for_agent_handoff() {
            // For regular commands (not agent handoff), check the "Use Agent" footer setting.
            // Agent handoff blocks always show the footer regardless of this setting.
            let is_user_command = active_block.requested_command_action_id().is_none();
            if is_user_command
                && (self.use_agent_footer.as_ref(app).did_user_dismiss()
                    || !*ai_settings.should_render_use_agent_footer_for_user_commands)
            {
                return false;
            }
        }

        // Don't show the use agent footer during LRCs in setup phase of ambient agent sessions.
        let is_shared_ambient_session = model.is_shared_ambient_agent_session();

        !self.is_input_box_visible(model, app)
            && ((active_block.is_eligible_to_tag_in_agent() && !is_shared_ambient_session)
                || active_block.is_eligible_for_agent_handoff())
    }

    /// Whether a toolbelt should be rendered as a persistent
    /// terminal-layout sibling instead of rich content inside the block list.
    pub(super) fn should_render_sticky_toolbelt_footer(
        &self,
        model: &TerminalModel,
        app: &AppContext,
    ) -> bool {
        let has_cli_agent = CLIAgentSessionsModel::as_ref(app)
            .session(self.view_id)
            .is_some();
        if has_cli_agent {
            return self.should_render_use_agent_footer(model, app);
        }

        *SessionSettings::as_ref(app).show_terminal_footer
            && !model.is_alt_screen_active()
            && !model
                .block_list()
                .active_block()
                .is_eligible_for_agent_handoff()
            && !self.use_agent_footer.as_ref(app).is_warpify_active(app)
    }

    /// Returns the detected CLI agent for the active block's command, if any.
    ///
    /// This method resolves aliases before detecting the CLI agent. For example,
    /// if a user has aliased `foo` to `claude`, running `foo` will detect Claude.
    /// Falls back to user-configured toolbar command patterns, returning the
    /// assigned agent (or `CLIAgent::Unknown` for unassigned patterns).
    ///
    /// The second tuple element is the custom command prefix (the first word of
    /// the command), present only when the agent was resolved via a custom
    /// toolbar command pattern rather than native detection.
    pub(super) fn detect_cli_agent_from_model(
        &self,
        model: &TerminalModel,
        ctx: &AppContext,
    ) -> Option<(CLIAgent, Option<String>)> {
        let active_block = model.block_list().active_block();

        if !active_block.is_active_and_long_running() {
            return None;
        }

        let command = active_block.command_with_secrets_obfuscated(false);

        let detected = self.active_block_session_id().and_then(|session_id| {
            self.sessions.read(ctx, |sessions, _| {
                let session = sessions.get(session_id)?;
                CLIAgent::detect(
                    &command,
                    Some(session.shell_family().escape_char()),
                    Some(session.aliases()),
                    ctx,
                )
            })
        });

        if let Some(agent) = detected {
            return Some((agent, None));
        }

        CompiledCommandsForCodingAgentToolbar::matched_agent(ctx, &command).map(|agent| {
            let prefix = command.split_whitespace().next().map(str::to_owned);
            (agent, prefix)
        })
    }

    fn active_long_running_command(&self) -> Option<String> {
        let model = self.model.lock();
        let active_block = model.block_list().active_block();
        active_block
            .is_active_and_long_running()
            .then(|| active_block.command_with_secrets_obfuscated(false))
    }

    pub(super) fn active_resume_command_seed(&self) -> Option<(AgentResumeProvider, String)> {
        self.active_long_running_command()
            .and_then(|command| agent_session_seed_from_restore_command(&command))
    }

    /// Identity for a session the user resumed directly through the provider CLI
    /// (`codex resume <id>`, `claude --resume <id>`), keyed by the agent command detection found.
    fn active_direct_resume_command_seed(
        &self,
        ctx: &ViewContext<Self>,
    ) -> Option<(AgentResumeProvider, String)> {
        let agent = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)?
            .agent;
        let provider = provider_for_agent(agent)?;
        let command = self.active_long_running_command()?;
        session_id_from_direct_resume_command(provider, &command)
            .map(|session_id| (provider, session_id))
    }

    /// Hydrates a manually resumed agent (the Clinch resume wrapper, or the provider CLI's own
    /// resume command) with its provider session identity. Command detection knows the agent but
    /// otherwise creates an anonymous session, which cannot load durable history or offer
    /// Transfer until an optional structured provider event arrives, and Codex emits none until
    /// the next prompt.
    pub(super) fn seed_cli_agent_from_active_resume_command(&self, ctx: &mut ViewContext<Self>) {
        let Some((provider, session_id)) = self
            .active_resume_command_seed()
            .or_else(|| self.active_direct_resume_command_seed(ctx))
        else {
            return;
        };

        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
            sessions.seed_resumed_session_if_unidentified(self.view_id, provider, session_id, ctx);
        });
    }

    /// Updates the UI during a long running command to agent "tagged-in state".
    ///
    /// An agent may be "tagged in" during a _user-executed_ long running command, where being
    /// 'tagged in' means the input is visible and locked in agent mode, presumably awaiting user
    /// submission of a prompt for the agent to interact with the command.
    pub(super) fn tag_in_agent_for_user_long_running_command(
        &mut self,
        ctx: &mut ViewContext<Self>,
    ) {
        if self
            .model
            .lock()
            .block_list()
            .active_block()
            .is_agent_tagged_in()
            || !self
                .model
                .lock()
                .block_list()
                .active_block()
                .is_eligible_to_tag_in_agent()
        {
            return;
        }

        self.model
            .lock()
            .block_list_mut()
            .active_block_mut()
            .set_is_agent_tagged_in(true);

        if !self.model.lock().is_alt_screen_active() {
            self.use_agent_footer.update(ctx, |footer, ctx| {
                footer.clear_warpify(ctx);
            });
            self.hide_use_agent_footer_in_blocklist(ctx);
        }

        self.input.update(ctx, |input, ctx| {
            input.set_input_mode_agent(true, ctx);
            input.clear_buffer_and_reset_undo_stack(ctx);
        });
        ctx.notify();

        let model = self.model.lock();
        let active_block = model.block_list().active_block();
        let conversation_id = active_block.ai_conversation_id();
        let block_id = active_block.id().clone();
        send_telemetry_from_ctx!(
            TelemetryEvent::CLISubagentControlStateChanged {
                conversation_id,
                block_id,
                control_state: CLISubagentControlState::AgentTaggedIn,
            },
            ctx
        );
    }

    /// Tags the agent "out". See docs on `tag_in_agent_for_user_long_running_command` for
    /// 'tagged-in' semantics.
    ///
    /// Hides the agent input and re-shows the 'Use agent' footer at the bottom of the block.
    pub(super) fn tag_out_agent_for_user_long_running_command(
        &mut self,
        ctx: &mut ViewContext<Self>,
    ) {
        if !self
            .model
            .lock()
            .block_list()
            .active_block()
            .is_agent_tagged_in()
        {
            return;
        }

        self.model
            .lock()
            .block_list_mut()
            .active_block_mut()
            .set_is_agent_tagged_in(false);

        if !self.model.lock().is_alt_screen_active() {
            self.maybe_show_use_agent_footer_in_blocklist(ctx);
        }

        self.input.update(ctx, |input, ctx| {
            input.set_input_mode_terminal(false, ctx);
        });
        self.redetermine_terminal_focus(ctx);

        ctx.notify();

        let model = self.model.lock();
        let active_block = model.block_list().active_block();
        let conversation_id = active_block.ai_conversation_id();
        let block_id = active_block.id().clone();
        send_telemetry_from_ctx!(
            TelemetryEvent::CLISubagentControlStateChanged {
                conversation_id,
                block_id,
                control_state: CLISubagentControlState::AgentTaggedOut,
            },
            ctx
        );
    }

    pub(super) fn maybe_show_use_agent_footer_in_blocklist(&mut self, ctx: &mut ViewContext<Self>) {
        // This is a bit of a hack- but it ensures we never show more than one footer in the
        // blocklist.
        self.hide_use_agent_footer_in_blocklist(ctx);
        let (should_render_footer, is_alt_screen_active, cli_agent) = {
            let model = self.model.lock();
            (
                self.should_render_use_agent_footer(&model, ctx),
                model.is_alt_screen_active(),
                CLIAgentSessionsModel::as_ref(ctx)
                    .session(self.view_id)
                    .map(|session| session.agent),
            )
        };
        if !should_render_footer {
            return;
        }

        // Send telemetry when showing CLI agent footer
        if let Some(cli_agent) = cli_agent {
            let cli_agent_type: CLIAgentType = cli_agent.into();
            send_telemetry_from_ctx!(
                TelemetryEvent::CLIAgentToolbarShown {
                    cli_agent: cli_agent_type,
                },
                ctx
            );
        }

        // Toolbelts are persistent terminal-layout children. Keeping them
        // out of the block list prevents them from scrolling with the embedded
        // agent UI. Alt-screen footers are also rendered by TerminalView.
        if self.should_render_sticky_toolbelt_footer(&self.model.lock(), ctx)
            || is_alt_screen_active
        {
            return;
        }

        let should_insert_after_block = !InputModeSettings::as_ref(ctx).is_pinned_to_top();

        self.insert_rich_content(
            None,
            self.use_agent_footer.clone(),
            None,
            RichContentInsertionPosition::Append {
                insert_below_long_running_block: should_insert_after_block,
            },
            ctx,
        );
    }

    pub(super) fn hide_use_agent_footer_in_blocklist(&mut self, ctx: &mut ViewContext<Self>) {
        let mut model = self.model.lock();
        let block_list = model.block_list_mut();
        block_list.remove_rich_content(self.use_agent_footer.id());
        ctx.notify();
    }

    /// Closes the CLI agent rich input session. Side effects (input config restore,
    /// buffer clear, hint text) are handled reactively by subscribers to
    /// `CLIAgentSessionsModelEvent::InputSessionChanged`.
    pub(in crate::terminal) fn close_cli_agent_rich_input(
        &mut self,
        reason: CLIAgentRichInputCloseReason,
        ctx: &mut ViewContext<Self>,
    ) {
        self.close_cli_agent_rich_input_impl(true, reason, ctx);
    }

    pub(in crate::terminal) fn close_cli_agent_rich_input_and_disable_auto_toggle(
        &mut self,
        ctx: &mut ViewContext<Self>,
    ) {
        self.close_cli_agent_rich_input_impl(false, CLIAgentRichInputCloseReason::Manual, ctx);
    }

    fn close_cli_agent_rich_input_impl(
        &mut self,
        should_auto_toggle_input: bool,
        reason: CLIAgentRichInputCloseReason,
        ctx: &mut ViewContext<Self>,
    ) {
        if !self.has_active_cli_agent_input_session(ctx) {
            return;
        }
        self.withdraw_one_box_command(ctx);

        // Save the current buffer text as a draft before closing, so it can
        // be restored if the user reopens the composer.
        let draft = self.input.as_ref(ctx).buffer_text(ctx);
        let view_id = self.view_id;
        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions_model, ctx| {
            sessions_model.set_draft(view_id, draft);
            sessions_model.close_input(view_id, should_auto_toggle_input, ctx);
        });

        let cli_agent_type: Option<CLIAgentType> = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|s| s.agent.into());
        if let Some(cli_agent) = cli_agent_type {
            send_telemetry_from_ctx!(
                TelemetryEvent::CLIAgentRichInputClosed { cli_agent, reason },
                ctx
            );
        }

        self.redetermine_terminal_focus(ctx);
        ctx.notify();
    }

    /// Conditionally closes CLI agent rich input after a prompt submission.
    /// When auto-toggle is active with a plugin listener that emits rich
    /// status, rich input stays open (status-change events manage visibility
    /// instead). Otherwise, respects the auto-dismiss-after-submit setting.
    fn maybe_close_rich_input_after_submit(&mut self, ctx: &mut ViewContext<Self>) {
        let session = CLIAgentSessionsModel::as_ref(ctx).session(self.view_id);
        let has_plugin = session
            .as_ref()
            .is_some_and(|s| s.supports_rich_status() && s.should_auto_toggle_input);
        let ai_settings = AISettings::as_ref(ctx);

        let should_close = if has_plugin && *ai_settings.auto_toggle_rich_input {
            false
        } else {
            *ai_settings.auto_dismiss_rich_input_after_submit
        };

        // The buffer itself is not cleared here: a rich input submission already cleared it, and
        // every other send (Remote Control, footer prompts, auto-continue, the coordinator) must
        // keep what the user is typing.
        if should_close {
            self.close_cli_agent_rich_input(CLIAgentRichInputCloseReason::Submit, ctx);
        }
    }

    pub(super) fn submit_cli_agent_rich_input(
        &mut self,
        text: String,
        ctx: &mut ViewContext<Self>,
    ) {
        if !self.has_active_cli_agent_input_session(ctx) {
            return;
        }
        if text.trim().is_empty() {
            return;
        }

        let prompt_length = text.chars().count();
        let cli_agent: Option<CLIAgentType> = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|s| s.agent.into());
        if let Some(cli_agent) = cli_agent {
            send_telemetry_from_ctx!(
                TelemetryEvent::CLIAgentRichInputSubmitted {
                    cli_agent,
                    prompt_length,
                },
                ctx
            );
        }

        // Clear any saved draft so submitted text isn't restored on the next open.
        let view_id = self.view_id;
        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions_model, _| {
            sessions_model.clear_draft(view_id);
        });

        let text_bytes = text.into_bytes();
        let strategy = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|s| rich_input_submit_strategy(s.agent, &text_bytes))
            .unwrap_or(RichInputSubmitStrategy::Inline);

        // Clear the buffer eagerly so that any close path (auto-dismiss,
        // auto-toggle, or a deferred timer) sees an empty buffer and doesn't
        // re-save the submitted text as a draft.
        self.input.update(ctx, |input, ctx| {
            input.clear_buffer_and_reset_undo_stack(ctx);
        });

        // Extract pending image attachments and clear them from the context
        // model before submission.
        let images: Vec<_> = self
            .ai_context_model
            .as_ref(ctx)
            .pending_images()
            .into_iter()
            .cloned()
            .collect();
        if !images.is_empty() {
            self.ai_context_model.update(ctx, |model, ctx| {
                model.clear_pending_images(ctx);
            });
        }

        // When the input starts with a known mode-switch prefix (e.g. `!` for
        // bash mode, `&` for background mode), write the prefix byte separately
        // with a small delay before the rest of the command. This gives CLI
        // agents like Claude Code time to recognise the prefix and switch modes
        // before the command text arrives.
        //
        // Only applied to known ASCII prefixes to avoid splitting multi-byte
        // UTF-8 characters.
        if text_bytes.len() > 1 && CLI_AGENT_MODE_SWITCH_PREFIXES.contains(&text_bytes[0]) {
            self.write_user_bytes_to_pty(vec![text_bytes[0]], ctx);
            let rest = text_bytes[1..].to_vec();
            ctx.spawn(
                Timer::after(CLI_AGENT_PTY_WRITE_DELAY),
                move |me, _, ctx| {
                    me.paste_images_then_submit_text(images, rest, strategy, ctx);
                },
            );
        } else {
            self.paste_images_then_submit_text(images, text_bytes, strategy, ctx);
        }
    }

    /// Copies the current unsent CLI-agent text without changing its composer or saved draft.
    pub(super) fn copy_cli_agent_draft(&mut self, ctx: &mut ViewContext<Self>) -> bool {
        self.copy_cli_agent_draft_with_clear(false, ctx)
    }

    pub(super) fn copy_and_clear_cli_agent_draft(&mut self, ctx: &mut ViewContext<Self>) -> bool {
        self.copy_cli_agent_draft_with_clear(true, ctx)
    }

    /// Copies the current unsent CLI-agent text, optionally clearing its composer.
    ///
    /// Clinch owns rich-input drafts directly. Native Claude Code and Codex TUIs own their editor
    /// state, so visible draft text is read from the live terminal grid and cleared with the
    /// agent's native editor action. If neither composer has text, a saved rich-input draft is
    /// used. Returns `false` without changing the clipboard when there is no draft text to copy.
    fn copy_cli_agent_draft_with_clear(
        &mut self,
        clear: bool,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let view_id = self.view_id;
        if self.has_active_cli_agent_input_session(ctx) {
            if clear && !self.input.as_ref(ctx).editor().as_ref(ctx).can_edit(ctx) {
                return false;
            }
            let draft = self.input.as_ref(ctx).buffer_text(ctx);
            let has_draft = !draft.is_empty();
            if has_draft {
                ctx.clipboard()
                    .write(warpui::clipboard::ClipboardContent::plain_text(draft));
            }
            if clear && has_draft {
                self.input.update(ctx, |input, ctx| {
                    input.clear_buffer_and_reset_undo_stack(ctx);
                });
                CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, _| {
                    sessions.clear_draft(view_id);
                });
            }
            return has_draft;
        }

        let agent = CLIAgentSessionsModel::as_ref(ctx)
            .session(view_id)
            .map(|session| session.agent);
        if matches!(agent, Some(CLIAgent::Claude | CLIAgent::Codex)) {
            let native_draft_and_clear_bytes = {
                let model = self.model.lock();
                let grid = cli_agent_native_grid(&model);
                match agent {
                    Some(CLIAgent::Claude) => claude_native_composer_draft(grid)
                        .map(|draft| (draft, claude_stash_prompt_bytes(&model))),
                    Some(CLIAgent::Codex) => codex_native_composer_draft(grid)
                        .map(|draft| (draft, codex_clear_prompt_bytes(&model))),
                    _ => None,
                }
            };

            if let Some((draft, clear_bytes)) = native_draft_and_clear_bytes {
                // Update the clipboard before sending the command that clears the native draft.
                ctx.clipboard()
                    .write(warpui::clipboard::ClipboardContent::plain_text(draft));
                if !clear {
                    return true;
                }
                if matches!(agent, Some(CLIAgent::Codex)) {
                    // Codex interprets Ctrl+C as an editor-only clear because the composer was
                    // validated as nonempty above. Do not mark the agent turn interrupted.
                    self.write_user_bytes_to_pty_without_cli_agent_interrupt_tracking(
                        clear_bytes,
                        ctx,
                    );
                } else {
                    self.write_user_bytes_to_pty(clear_bytes, ctx);
                }
                return true;
            }
        }

        let Some(draft) = CLIAgentSessionsModel::as_ref(ctx)
            .session(view_id)
            .and_then(|session| session.draft_text.clone())
            .filter(|draft| !draft.is_empty())
        else {
            return false;
        };
        ctx.clipboard()
            .write(warpui::clipboard::ClipboardContent::plain_text(draft));
        if clear {
            CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, _| {
                sessions.clear_draft(view_id);
            });
        }
        true
    }

    /// Queue guard changes for human input or foreground replacement, not provider progress.
    pub(crate) fn local_control_queue_guard(&self) -> String {
        format!(
            "{}:{:?}",
            self.coordination_user_input_epoch,
            self.model.lock().block_list().active_block().id()
        )
    }

    /// Restoration is complete when the exact seeded session has a live provider notification
    /// or a native composer. Drafts and ongoing work do not make restoration unsuccessful.
    pub(crate) fn agent_restore_is_ready(&self, ctx: &AppContext) -> bool {
        let Some(session) = CLIAgentSessionsModel::as_ref(ctx).session(self.view_id) else {
            return false;
        };
        let model = self.model.lock();
        let block = model.block_list().active_block();
        if !block.is_active_and_long_running() {
            return false;
        }
        if session.received_rich_notification {
            return true;
        }
        native_composer_area(cli_agent_native_grid(&model), session.agent).is_some()
    }

    /// Whether a restart right now would cut this pane's agent off mid-turn: working, or waiting on
    /// a permission prompt or question that only exists inside the running process.
    pub(crate) fn agent_is_mid_turn(&self, ctx: &AppContext) -> bool {
        let Some(session) = CLIAgentSessionsModel::as_ref(ctx).session(self.view_id) else {
            return false;
        };
        if !session.agent.has_clinch_hooks() || session.is_remote() {
            return false;
        }
        if matches!(
            session.status,
            crate::terminal::cli_agent_sessions::CLIAgentSessionStatus::Blocked { .. }
        ) {
            return true;
        }
        if session.supports_rich_status() {
            self.cli_agent_shows_working(session)
        } else {
            self.observed_agent_state(session) == ObservedAgentState::Working
        }
    }

    /// Whether this pane's agent shows an input box with nothing in it. A picker or a dialog at
    /// startup, which a typed prompt would answer by accident, doesn't count.
    ///
    /// Devin's input box isn't read from the screen yet. The hook its session reports when it
    /// starts is the nearest evidence that it has finished loading.
    pub(crate) fn agent_composer_is_empty(&self, ctx: &AppContext) -> bool {
        CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .is_some_and(|session| match session.agent {
                CLIAgent::Devin => session.received_rich_notification,
                agent => matches!(self.native_composer(agent), Some(NativeComposer::Empty)),
            })
    }

    fn native_composer(&self, agent: CLIAgent) -> Option<NativeComposer> {
        let model = self.model.lock();
        native_composer_area(cli_agent_native_grid(&model), agent).map(|area| area.composer)
    }

    /// The session's state as its title and screen show it. Used until a hook reports one.
    pub(crate) fn observed_agent_state(&self, session: &CLIAgentSession) -> ObservedAgentState {
        observed_agent_state_from(
            title_shows_working(session.agent, &self.terminal_title_from_shell()),
            self.native_composer(session.agent).as_ref(),
        )
    }

    /// Names the unsent input that makes readiness report `human_input_or_draft`, if any.
    ///
    /// Unacknowledged keystrokes block until they settle and the provider's own composer is
    /// provably empty; a hidden or unrecognized composer is never assumed to be empty.
    pub(crate) fn local_control_draft_source(&self, ctx: &AppContext) -> Option<&'static str> {
        let session = CLIAgentSessionsModel::as_ref(ctx).session(self.view_id)?;
        if self.has_active_cli_agent_input_session(ctx)
            && !self.input.as_ref(ctx).buffer_text(ctx).is_empty()
        {
            return Some("rich_input");
        }
        let composer = self.native_composer(session.agent);
        if matches!(composer, Some(NativeComposer::Draft(_))) {
            return Some("native_composer");
        }
        if session
            .draft_text
            .as_ref()
            .is_some_and(|text| !text.is_empty())
        {
            return Some("saved_draft");
        }
        match self.coordination_unacked_input_at {
            Some(at) if at.elapsed() < COORDINATION_INPUT_SETTLE => Some("recent_input"),
            Some(_) if composer != Some(NativeComposer::Empty) => Some("unverified_composer"),
            _ => None,
        }
    }

    /// Revision includes input epochs and provider state; inspection itself never consumes input.
    pub(crate) fn local_control_agent_readiness(
        &self,
        ctx: &AppContext,
    ) -> (String, Option<&'static str>) {
        self.agent_readiness(false, ctx)
    }

    /// Readiness for a message from `origin`. Clinch's own first message to a Coordinator that
    /// has had no conversation can't wait for the agent to name one, because Codex names its
    /// conversation only when that first prompt arrives. It goes once the agent's empty composer
    /// is on screen instead, with every other check unchanged.
    pub(crate) fn agent_send_readiness(
        &self,
        origin: AgentSendOrigin,
        ctx: &AppContext,
    ) -> (String, Option<&'static str>) {
        let first_message = origin == AgentSendOrigin::Clinch
            && self.coordinator_has_no_conversation(ctx)
            && self.agent_composer_is_empty(ctx);
        self.agent_readiness(first_message, ctx)
    }

    fn agent_readiness(
        &self,
        first_message: bool,
        ctx: &AppContext,
    ) -> (String, Option<&'static str>) {
        use std::hash::{Hash, Hasher};

        use crate::terminal::cli_agent_sessions::CLIAgentSessionStatus;
        let Some(session) = CLIAgentSessionsModel::as_ref(ctx).session(self.view_id) else {
            return (String::new(), Some("no_agent"));
        };
        let draft_source = self.local_control_draft_source(ctx);
        // These read the model, so they come before the lock below.
        let observed =
            (!session.supports_rich_status()).then(|| self.observed_agent_state(session));
        // With hooks, the same check as the sidebar's working dot, so a session it shows as running
        // never takes a send. Without hooks only the screen counts: no Stop event will ever clear a
        // turn marked started by our own submission.
        let shows_working = match observed {
            Some(observed) => observed == ObservedAgentState::Working,
            None => self.cli_agent_shows_working(session),
        };
        let model = self.model.lock();
        let block = model.block_list().active_block();
        let reason = if self.agent_stop_is_pending() {
            // Clinch is stopping this agent to put its tab to sleep. Nothing may be typed into
            // it, and a queued message waits until it is asleep and then wakes it.
            Some("going_to_sleep")
        } else if self.deferred_agent_start.is_some() {
            // An asleep tab: restored without starting its agent, or put to sleep since. A
            // message to it wakes it.
            Some("not_started")
        } else if self.deferred_agent_is_starting()
            && (!block.is_active_and_long_running() || !session.supports_rich_status())
        {
            // Released but still booting: not yet owning the terminal, or not yet
            // reporting status through its hooks. Queued messages wait this out.
            Some("starting")
        } else if !session.agent.has_clinch_hooks() {
            Some("unsupported_provider")
        } else if session.is_remote() {
            Some("remote_session")
        } else if session.session_key().is_none() && !first_message {
            Some("unknown_conversation")
        } else if observed == Some(ObservedAgentState::Unknown) && !first_message {
            Some("status_unavailable")
        } else if self.coordination_send_pending {
            Some("submission_pending")
        } else if !block.is_active_and_long_running()
            || block.is_agent_in_control()
            || model.shared_session_status().is_viewer()
        {
            Some("agent_not_writable")
        } else if matches!(session.status, CLIAgentSessionStatus::Blocked { .. }) {
            Some("interactive_attention_required")
        } else if session.session_context.stop_reason.is_some() {
            Some("rate_limited")
        } else if draft_source.is_some() {
            Some("human_input_or_draft")
        } else if shows_working {
            Some("working")
        } else {
            None
        };
        drop(model);
        let reason = reason.or_else(|| {
            crate::remote_control::has_writer_for_terminal(self.view_id, ctx)
                .then_some("remote_writer")
        });
        let mut hash = std::collections::hash_map::DefaultHasher::new();
        format!(
            "{:?}:{:?}:{:?}:{}:{}:{:?}",
            session.agent,
            session.session_context.session_id,
            session.status,
            self.coordination_input_epoch,
            session.prompt_count(),
            reason
        )
        .hash(&mut hash);
        (format!("{:016x}", hash.finish()), reason)
    }

    /// Stop only the current working turn, preserving the PTY, identity and actual human input.
    pub(crate) fn local_control_interrupt_agent(
        &mut self,
        expected_revision: &str,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let (revision, reason) = self.local_control_agent_readiness(ctx);
        if revision != expected_revision
            || reason != Some("working")
            || crate::remote_control::has_writer_for_terminal(self.view_id, ctx)
        {
            return false;
        }
        let bytes =
            mode_correct_control_key_bytes(&self.model.lock(), "escape", "escape", "\u{1b}", 0x1b);
        self.coordination_user_input_epoch = self.coordination_user_input_epoch.wrapping_add(1);
        self.coordination_input_epoch = self.coordination_input_epoch.wrapping_add(1);
        self.cancel_auto_continue_on_user_input(ctx);
        self.write_to_pty(bytes, ctx);
        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
            sessions.mark_project_cli_agent_turn_interrupted_from_user_input(self.view_id, ctx);
        });
        true
    }

    /// Types `text` into the agent and submits it, with a second identity/input check before the
    /// provider-specific Enter. A send from the local control CLI also needs local control on, both
    /// before typing, so text that would never be submitted stays out of the composer, and again
    /// before Enter.
    #[cfg(feature = "local_tty")]
    pub(crate) fn local_control_send_agent_text(
        &mut self,
        text: String,
        expected_revision: &str,
        origin: AgentSendOrigin,
        completion: impl FnOnce(bool) + Send + 'static,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let (revision, unavailable) = self.agent_send_readiness(origin, ctx);
        let mut completion = LocalAgentDeliveryCompletion(Some(Box::new(completion)));
        if revision != expected_revision || unavailable.is_some() || !origin.allowed(ctx) {
            return false;
        }
        let session = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .expect("validated agent");
        let identity = session.session_key();
        let agent = session.agent;
        let input_epoch = self.coordination_input_epoch;
        let block_id = self.model.lock().block_list().active_block().id().clone();
        let text_bytes = text.into_bytes();
        let starts_turn = submission_starts_agent_turn(&text_bytes);
        let strategy = rich_input_submit_strategy(agent, &text_bytes);
        self.coordination_send_pending = true;
        self.start_one_box_send_grace(ctx);
        // write_to_pty avoids marking our own insertion as intervening human input.
        self.write_to_pty(strategy.composer_bytes(text_bytes), ctx);
        ctx.spawn(Timer::after(strategy.enter_delay()), move |me, _, ctx| {
            let same_ready_session = CLIAgentSessionsModel::as_ref(ctx)
                .session(me.view_id)
                .is_some_and(|session| {
                    session.agent == agent
                        && session.session_key() == identity
                        && !session.is_remote()
                        && !session.turn_blocks_submission()
                        && !matches!(session.status, crate::terminal::cli_agent_sessions::CLIAgentSessionStatus::Blocked { .. })
                        && session.session_context.stop_reason.is_none()
                        && session.draft_text.as_ref().is_none_or(String::is_empty)
                });
            let same_foreground = {
                let model = me.model.lock();
                let block = model.block_list().active_block();
                block.id() == &block_id
                    && block.is_active_and_long_running()
                    && !block.is_agent_in_control()
                    && !model.shared_session_status().is_viewer()
            };
            let rich_input_empty = !me.has_active_cli_agent_input_session(ctx)
                || me.input.as_ref(ctx).buffer_text(ctx).is_empty();
            let valid = me.coordination_input_epoch == input_epoch
                && origin.allowed(ctx)
                && !crate::remote_control::has_writer_for_terminal(me.view_id, ctx)
                && same_ready_session
                && same_foreground
                && rich_input_empty;
            me.coordination_send_pending = false;
            me.coordination_unacked_input_at = Some(Instant::now());
            me.coordination_input_epoch = me.coordination_input_epoch.wrapping_add(1);
            if valid {
                me.write_to_pty(vec![b'\r'], ctx);
                if starts_turn {
                    CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
                        sessions.mark_project_cli_agent_turn_started_from_clinch_submission(me.view_id, ctx);
                    });
                }
                me.maybe_close_rich_input_after_submit(ctx);
            }
            if let Some(callback) = completion.0.take() {
                callback(valid);
            }
        });
        true
    }

    #[cfg(not(feature = "local_tty"))]
    pub(crate) fn local_control_send_agent_text(
        &mut self,
        _text: String,
        _expected_revision: &str,
        _origin: AgentSendOrigin,
        _completion: impl FnOnce(bool) + Send + 'static,
        _ctx: &mut ViewContext<Self>,
    ) -> bool {
        false
    }

    /// Submits `text` as a prompt to the active CLI agent on this terminal by
    /// writing it to the PTY using the agent-specific submission strategy
    /// (the same pipeline as the CLI agent rich input composer).
    ///
    /// Intended for callers that produce prompts outside the rich input
    /// editor (e.g. shared-session viewer follow-up prompts). Returns whether
    /// submission was initiated; `false` means there was no active session,
    /// no text, or the agent currently owned the PTY input path.
    #[cfg(feature = "local_tty")]
    pub(crate) fn submit_text_to_cli_agent_pty(
        &mut self,
        text: String,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        self.submit_text_to_cli_agent_pty_with_origin(text, true, ctx)
    }

    /// Submits text produced by Remote Control, a shared-session viewer, or automation without
    /// representing it as physical input from the Mac's keyboard.
    #[cfg(feature = "local_tty")]
    pub(crate) fn submit_external_text_to_cli_agent_pty(
        &mut self,
        text: String,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        self.submit_text_to_cli_agent_pty_with_origin(text, false, ctx)
    }

    #[cfg(feature = "local_tty")]
    fn submit_text_to_cli_agent_pty_with_origin(
        &mut self,
        text: String,
        is_desktop_input: bool,
        ctx: &mut ViewContext<Self>,
    ) -> bool {
        let Some(agent) = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|s| s.agent)
        else {
            return false;
        };

        let text_bytes = text.into_bytes();
        if text_bytes.is_empty() {
            return false;
        }
        if self
            .model
            .lock()
            .block_list()
            .active_block()
            .is_agent_in_control()
        {
            return false;
        }

        let strategy = rich_input_submit_strategy(agent, &text_bytes);
        self.write_cli_agent_text_then_submit(text_bytes, strategy, is_desktop_input, ctx);
        true
    }

    /// Opens a one-shot Claude Code ↔ Codex transfer in a new tab, leaving the
    /// source agent and its tab untouched.
    #[cfg(feature = "local_tty")]
    fn open_cli_agent_transfer_in_new_tab(&mut self, ctx: &mut ViewContext<Self>) {
        // A resumed agent can be visible before command detection or its provider hook has
        // attached the conversation ID. Retry using this pane's exact resume command on click.
        self.seed_cli_agent_from_active_resume_command(ctx);
        let Some((source_agent, mut session_context)) = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|session| (session.agent, session.session_context.clone()))
        else {
            self.show_error_toast(
                "This pane no longer has an active agent conversation to transfer.".to_owned(),
                ctx,
            );
            return;
        };
        if nonempty(session_context.session_id.as_deref()).is_none()
            && nonempty(session_context.transcript_path.as_deref()).is_none()
        {
            self.show_error_toast(
                format!(
                    "Clinch has not identified this conversation yet. Wait a moment and try again, \
                     or resume {} using the conversation's session ID.",
                    source_agent.display_name()
                ),
                ctx,
            );
            return;
        }
        // Agent hook metadata can lag behind the terminal's working-directory updates.
        // Prefer the live pane directory so the target agent starts exactly where the source
        // conversation is running, while keeping the recorded directory as a fallback.
        session_context.cwd = self.pwd_if_local(ctx).or(session_context.cwd);
        let Some(shell_type) = self.active_session_shell_type(ctx) else {
            self.show_error_toast(
                "Could not detect this pane's shell for the agent transfer.".to_string(),
                ctx,
            );
            return;
        };
        let Some(transfer) = build_cli_agent_transfer(source_agent, &session_context, shell_type)
        else {
            self.show_error_toast(
                "The current agent has not reported a session ID or transcript yet.".to_string(),
                ctx,
            );
            return;
        };

        ctx.emit(super::Event::TransferCliAgentSession {
            from: source_agent,
            command: transfer.launch_command,
            cwd: transfer.cwd,
        });
    }

    /// Simulates clipboard image paste for each pending image attachment by
    /// writing the image to the system clipboard and sending Ctrl+V to the PTY.
    /// After all images are pasted, the text prompt is sent via the normal
    /// submission strategy.
    ///
    /// Uses a single async task that hops back to the view context via
    /// [`ViewSpawner`] for each image, rather than chaining per-image timers.
    /// If the rich input session closes mid-paste, the loop exits early so we
    /// don't leak Ctrl+V bytes into an unrelated PTY context.
    fn paste_images_then_submit_text(
        &mut self,
        images: Vec<ImageContext>,
        text_bytes: Vec<u8>,
        strategy: RichInputSubmitStrategy,
        ctx: &mut ViewContext<Self>,
    ) {
        // Bail if the rich input session was closed before we got here.
        if !self.has_active_cli_agent_input_session(ctx) {
            return;
        }

        if images.is_empty() {
            self.write_cli_agent_text_then_submit(text_bytes, strategy, true, ctx);
            return;
        }

        let spawner = ctx.spawner();
        ctx.spawn(
            async move {
                for image in images {
                    // Decode off the main thread; log and skip on failure.
                    let raw_bytes =
                        match base64::engine::general_purpose::STANDARD.decode(&image.data) {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                log::error!(
                                    "Failed to decode base64 image data for {}",
                                    image.file_name
                                );
                                continue;
                            }
                        };

                    // Hop back to the view to write the clipboard + Ctrl+V.
                    // Returns false if the input session has closed, in which
                    // case we stop pasting and skip the final text submit.
                    let should_continue = spawner
                        .spawn(move |me, ctx| {
                            if !me.has_active_cli_agent_input_session(ctx) {
                                return false;
                            }
                            ctx.clipboard().write(ClipboardContent {
                                images: Some(vec![ImageData {
                                    data: raw_bytes,
                                    mime_type: image.mime_type,
                                    filename: Some(image.file_name),
                                }]),
                                ..Default::default()
                            });
                            me.write_user_bytes_to_pty(cli_agent_paste_keystroke_bytes(), ctx);
                            true
                        })
                        .await;

                    if !matches!(should_continue, Ok(true)) {
                        return false;
                    }

                    // Give the CLI agent time to read from the clipboard before
                    // we overwrite it with the next image (or send the text).
                    Timer::after(CLI_AGENT_IMAGE_PASTE_DELAY).await;
                }
                true
            },
            move |me, ok, ctx| {
                if !ok || !me.has_active_cli_agent_input_session(ctx) {
                    return;
                }
                me.write_cli_agent_text_then_submit(text_bytes, strategy, true, ctx);
            },
        );
    }

    /// Mirrors the CLI-agent Cmd+V image-paste path in `TerminalView::paste`
    /// for dropped image files: reads each file, writes its bytes to the
    /// system clipboard as image data, and sends the agent's paste keystroke
    /// to the PTY so the agent reads the image directly. This produces the
    /// same outcome as if the user had copied the image to their clipboard
    /// and pressed Cmd+V over the agent's TUI.
    pub(super) fn paste_dropped_images_to_cli_agent(
        &mut self,
        image_filepaths: Vec<String>,
        ctx: &mut ViewContext<Self>,
    ) {
        if image_filepaths.is_empty() {
            return;
        }
        let spawner = ctx.spawner();
        ctx.spawn(
            async move {
                for path_str in image_filepaths {
                    // Stat first so a multi-GB drop doesn't load into memory
                    // before we reject it. CLI agents handle their own
                    // compression, so the cap only exists to bound memory use.
                    match async_fs::metadata(&path_str).await {
                        Ok(meta) if (meta.len() as usize) > MAX_IMAGE_SIZE_BYTES_FOR_CLI_AGENT => {
                            let filename = Path::new(&path_str)
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path_str.clone());
                            let limit_mb = MAX_IMAGE_SIZE_BYTES_FOR_CLI_AGENT / 1_000_000;
                            let msg = format!(
                                "{filename} is too large to send to the agent (limit {limit_mb}MB)."
                            );
                            let _ = spawner
                                .spawn(move |me, ctx| {
                                    me.show_error_toast(msg, ctx);
                                })
                                .await;
                            continue;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            log::error!("Failed to stat dropped image {path_str}: {e}");
                            continue;
                        }
                    }

                    let bytes = match async_fs::read(&path_str).await {
                        Ok(b) => b,
                        Err(e) => {
                            log::error!("Failed to read dropped image {path_str}: {e}");
                            continue;
                        }
                    };
                    let path = Path::new(&path_str);
                    let filename = path.file_name().map(|n| n.to_string_lossy().into_owned());
                    let sniff_len = bytes.len().min(MIME_SNIFF_BYTES);
                    let mime_type = infer_mime_type(path, &bytes[..sniff_len]);

                    // Hop back to the view to write the clipboard + paste
                    // keystroke. Bail if the CLI agent session disappeared,
                    // OR if the agent's long-running block exited while we
                    // were reading off-thread — without that second check
                    // the paste byte would leak into the shell after the
                    // agent quit, since the session entry can outlive its
                    // foreground block.
                    let should_continue = spawner
                        .spawn(move |me, ctx| {
                            if !me.has_active_cli_agent_session(ctx) {
                                return false;
                            }
                            let still_long_running = me
                                .model
                                .lock()
                                .block_list()
                                .active_block()
                                .is_active_and_long_running();
                            if !still_long_running {
                                return false;
                            }
                            ctx.clipboard().write(ClipboardContent {
                                images: Some(vec![ImageData {
                                    data: bytes,
                                    mime_type,
                                    filename,
                                }]),
                                ..Default::default()
                            });
                            me.write_user_bytes_to_pty(cli_agent_paste_keystroke_bytes(), ctx);
                            true
                        })
                        .await;

                    if !matches!(should_continue, Ok(true)) {
                        return;
                    }

                    // Give the CLI agent time to read from the clipboard
                    // before we overwrite it with the next image.
                    Timer::after(CLI_AGENT_IMAGE_PASTE_DELAY).await;
                }
            },
            |_, _, _| {},
        );
    }

    /// Writes the input text to the PTY and then sends a carriage return to
    /// submit it, using the agent-specific strategy. After the submission is
    /// complete (synchronously for the inline strategies, after a timer for
    /// the delayed strategies), closes the rich input if the user's settings
    /// request auto-dismissal.
    fn write_cli_agent_text_then_submit(
        &mut self,
        text_bytes: Vec<u8>,
        strategy: RichInputSubmitStrategy,
        is_desktop_input: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        self.start_one_box_send_grace(ctx);
        // This pipeline is only reached with a known, non-empty agent prompt. Mark it directly
        // instead of inferring activity from arbitrary carriage returns written to the raw TUI;
        // those can also confirm startup menus or be sent while the agent is idle.
        if submission_starts_agent_turn(&text_bytes) {
            let view_id = self.view_id;
            CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions, ctx| {
                sessions.mark_project_cli_agent_turn_started_from_clinch_submission(view_id, ctx);
            });
        }

        let mut bytes = strategy.composer_bytes(text_bytes);
        match strategy {
            RichInputSubmitStrategy::Inline => {
                bytes.extend_from_slice(b"\r");
                self.write_cli_agent_bytes(bytes, is_desktop_input, ctx);
                self.maybe_close_rich_input_after_submit(ctx);
            }
            RichInputSubmitStrategy::BracketedPaste => {
                self.write_cli_agent_bytes(bytes, is_desktop_input, ctx);
                self.write_cli_agent_bytes(b"\r".to_vec(), is_desktop_input, ctx);
                self.maybe_close_rich_input_after_submit(ctx);
            }
            RichInputSubmitStrategy::DelayedEnter
            | RichInputSubmitStrategy::BracketedPasteDelayedEnter(_) => {
                self.write_cli_agent_bytes(bytes, is_desktop_input, ctx);
                ctx.spawn(Timer::after(strategy.enter_delay()), move |me, _, ctx| {
                    me.write_cli_agent_bytes(b"\r".to_vec(), is_desktop_input, ctx);
                    me.maybe_close_rich_input_after_submit(ctx);
                });
            }
        }
    }

    fn write_cli_agent_bytes(
        &mut self,
        bytes: Vec<u8>,
        is_desktop_input: bool,
        ctx: &mut ViewContext<Self>,
    ) {
        if is_desktop_input {
            self.write_user_bytes_to_pty(bytes, ctx);
        } else {
            self.write_viewer_bytes_to_pty(bytes, ctx);
        }
    }

    pub(in crate::terminal) fn open_cli_agent_rich_input(
        &mut self,
        entrypoint: CLIAgentInputEntrypoint,
        ctx: &mut ViewContext<Self>,
    ) {
        if !FeatureFlag::CLIAgentRichInput.is_enabled()
            || self.has_active_cli_agent_input_session(ctx)
        {
            return;
        }

        // The Ctrl-G binding and footer button are both gated on an active CLI
        // agent session, so the session should always exist here.
        let Some(cli_agent) = CLIAgentSessionsModel::as_ref(ctx)
            .session(self.view_id)
            .map(|session| session.agent)
        else {
            return;
        };

        let ai_input_model = self.ai_input_model.as_ref(ctx);
        let previous_input_config = ai_input_model.input_config();
        let previous_was_lock_set_with_empty_buffer =
            ai_input_model.was_lock_set_with_empty_buffer();

        let view_id = self.view_id;
        CLIAgentSessionsModel::handle(ctx).update(ctx, |sessions_model, ctx| {
            sessions_model.open_input(
                view_id,
                entrypoint,
                previous_input_config,
                previous_was_lock_set_with_empty_buffer,
                true,
                ctx,
            );
        });

        send_telemetry_from_ctx!(
            TelemetryEvent::CLIAgentRichInputOpened {
                cli_agent: cli_agent.into(),
                entrypoint,
            },
            ctx
        );

        // Input mode switch, buffer clear, draft restoration, and hint text
        // are handled reactively by Input's subscription to InputSessionChanged.
        self.redetermine_terminal_focus(ctx);
        ctx.notify();
    }
}

/// Restores the shared footer's action-handling view boundary when its terminal-mode elements
/// are rendered inside [`UseAgentToolbar`].
struct TerminalModeFooterActionRelay {
    agent_input_footer: ViewHandle<AgentInputFooter>,
}

impl TerminalModeFooterActionRelay {
    fn new(agent_input_footer: ViewHandle<AgentInputFooter>) -> Self {
        Self { agent_input_footer }
    }
}

impl Entity for TerminalModeFooterActionRelay {
    type Event = ();
}

impl View for TerminalModeFooterActionRelay {
    fn ui_name() -> &'static str {
        "TerminalModeFooterActionRelay"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        self.agent_input_footer
            .as_ref(app)
            .render_terminal_mode_footer(app)
    }
}

impl TypedActionView for TerminalModeFooterActionRelay {
    type Action = AgentInputFooterAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        self.agent_input_footer.update(ctx, |footer, ctx| {
            footer.handle_action(action, ctx);
        });
    }
}

/// Footer rendered at the bottom of the active long-running block or terminal layout.
///
/// For regular commands, displays a 'Use agent' keystroke button to enter agent mode.
/// For CLI agent commands (e.g., Claude Code, Gemini CLI, Codex), displays a specialized
/// sticky toolbelt with image attachment, voice input, file explorer, view changes, and share
/// buttons.
pub struct UseAgentToolbar {
    terminal_view_id: EntityId,
    terminal_model: Arc<FairMutex<TerminalModel>>,

    // Standard "Use agent" UI
    button: ViewHandle<ActionButton>,
    give_control_back_button: ViewHandle<ActionButton>,
    dismiss_button: ViewHandle<ActionButton>,
    dont_show_again_button: ViewHandle<ActionButton>,

    // Shared agent input footer (renders CLI agent mode when a CLI session is active).
    agent_input_footer: ViewHandle<AgentInputFooter>,

    // The plain-terminal footer renders the shared footer's elements outside its view tree.
    // Relay their typed actions back to that shared footer so clicks are handled.
    terminal_mode_footer_action_relay: ViewHandle<TerminalModeFooterActionRelay>,

    // Warpify footer UI (shown when a subshell/SSH command is detected).
    warpify_footer_view: ViewHandle<WarpifyFooterView>,

    // `true` if the user has dismissed the footer.
    //
    // Footer dismissal is terminal pane-scoped, e.g. dismissal hides the footer for this
    // specific terminal pane for the lifetime of the pane.
    did_user_dismiss: bool,
}

impl UseAgentToolbar {
    pub(crate) fn new(
        terminal_view_id: EntityId,
        terminal_model: Arc<FairMutex<TerminalModel>>,
        model_event_dispatcher: &ModelHandle<ModelEventDispatcher>,
        agent_input_footer: ViewHandle<AgentInputFooter>,
        ctx: &mut ViewContext<Self>,
    ) -> Self {
        let button_size = ButtonSize::XSmall;

        let button = ctx.add_typed_action_view(|ctx| {
            ActionButton::new(
                "Use agent",
                AgentFooterButtonTheme::new(Some(terminal_model.clone())),
            )
            .with_icon(Icon::Oz)
            .with_keybinding(KeystrokeSource::Fixed(USE_AGENT_KEYSTROKE.clone()), ctx)
            .with_size(button_size)
            .with_tooltip("Ask the Clinch agent to assist")
            .with_tooltip_alignment(TooltipAlignment::Left)
            .on_click(|ctx| {
                ctx.dispatch_typed_action(TerminalAction::SetInputModeAgent);
            })
        });
        let give_control_back_button = ctx.add_typed_action_view(|ctx| {
            ActionButton::new(
                "Give control back to agent",
                AgentFooterButtonTheme::new(Some(terminal_model.clone())),
            )
            .with_icon(Icon::Oz)
            .with_keybinding(KeystrokeSource::Fixed(USE_AGENT_KEYSTROKE.clone()), ctx)
            .with_size(button_size)
            .with_tooltip("Ask the Clinch agent to resume")
            .with_tooltip_alignment(TooltipAlignment::Left)
            .on_click(|ctx| {
                ctx.dispatch_typed_action(TerminalAction::SetInputModeAgent);
            })
        });
        let dismiss_button = ctx.add_typed_action_view(|_| {
            ActionButton::new(
                "Dismiss",
                AgentFooterButtonTheme::new(Some(terminal_model.clone())),
            )
            .on_click(|ctx| {
                ctx.dispatch_typed_action(UseAgentToolbarAction::Dismiss { permanently: false });
            })
            .with_size(button_size)
        });
        let dont_show_again_button = ctx.add_typed_action_view(|_| {
            ActionButton::new(
                "Don't show again",
                AgentFooterButtonTheme::new(Some(terminal_model.clone())),
            )
            .on_click(|ctx| {
                ctx.dispatch_typed_action(UseAgentToolbarAction::Dismiss { permanently: true });
            })
            .with_size(button_size)
        });

        // Subscribe to agent input footer events to forward CLI-relevant ones.
        ctx.subscribe_to_view(&agent_input_footer, |me, _, event, ctx| {
            me.handle_agent_input_footer_event(event, ctx);
        });

        let terminal_mode_footer_action_relay = ctx.add_typed_action_view(|_| {
            TerminalModeFooterActionRelay::new(agent_input_footer.clone())
        });

        let warpify_footer_view =
            ctx.add_typed_action_view(|ctx| WarpifyFooterView::new(terminal_model.clone(), ctx));

        ctx.subscribe_to_view(&warpify_footer_view, |me, _, event, ctx| {
            me.handle_warpify_footer_event(event, ctx);
        });

        ctx.subscribe_to_model(model_event_dispatcher, |me, _, event, ctx| {
            if let ModelEvent::TerminalModeSwapped(..) = event {
                me.notify_and_notify_children(ctx);
            }
        });

        // Re-render when the CLI agent session state changes (e.g. status updates
        // from the plugin, session started/ended).
        let cli_agent_sessions = CLIAgentSessionsModel::handle(ctx);
        ctx.subscribe_to_model(&cli_agent_sessions, move |me, _, event, ctx| {
            if event.terminal_view_id() != terminal_view_id {
                return;
            }
            me.notify_and_notify_children(ctx);
        });

        // Re-render when this pane's rate-limit auto-continue state changes
        // (toggle flipped, a continue armed, or a pending continue cancelled),
        // so the footer toggle's label tracks live state.
        let auto_continue_model = AutoContinueModel::handle(ctx);
        ctx.subscribe_to_model(&auto_continue_model, move |me, _, event, ctx| {
            if event.terminal_view_id() != terminal_view_id {
                return;
            }
            me.notify_and_notify_children(ctx);
        });

        ctx.subscribe_to_model(&SessionSettings::handle(ctx), |me, _, event, ctx| {
            if matches!(
                event,
                SessionSettingsChangedEvent::TerminalToolbarChipSelectionSetting { .. }
                    | SessionSettingsChangedEvent::ShowTerminalFooter { .. }
            ) {
                me.notify_and_notify_children(ctx);
            }
        });

        Self {
            terminal_view_id,
            button,
            give_control_back_button,
            dismiss_button,
            dont_show_again_button,
            agent_input_footer,
            terminal_mode_footer_action_relay,
            warpify_footer_view,
            terminal_model,
            did_user_dismiss: false,
        }
    }

    fn handle_agent_input_footer_event(
        &mut self,
        event: &AgentInputFooterEvent,
        ctx: &mut ViewContext<Self>,
    ) {
        // Forward CLI-relevant events from the shared agent input footer.
        match event {
            AgentInputFooterEvent::WriteToPty(text) => {
                ctx.emit(UseAgentToolbarEvent::WriteToPty(text.clone()));
            }
            AgentInputFooterEvent::LaunchTerminalCodex(args) => {
                ctx.emit(UseAgentToolbarEvent::LaunchTerminalCodex(args));
            }
            AgentInputFooterEvent::InsertIntoCLIRichInput(text) => {
                ctx.emit(UseAgentToolbarEvent::InsertIntoRichInput(text.clone()));
            }
            AgentInputFooterEvent::ToggleCodeReviewPane(agent) => {
                ctx.emit(UseAgentToolbarEvent::ToggleCodeReviewPane(*agent));
            }
            AgentInputFooterEvent::ToggleFileExplorer(agent) => {
                ctx.emit(UseAgentToolbarEvent::ToggleFileExplorer(*agent));
            }
            AgentInputFooterEvent::ForkSession => {
                ctx.emit(UseAgentToolbarEvent::ForkSession);
            }
            AgentInputFooterEvent::SubmitTextToCliAgent(text) => {
                ctx.emit(UseAgentToolbarEvent::SubmitTextToCliAgent(text.clone()));
            }
            AgentInputFooterEvent::CopyDraft => {
                ctx.emit(UseAgentToolbarEvent::CopyDraft);
            }
            AgentInputFooterEvent::CopyAndClearDraft => {
                ctx.emit(UseAgentToolbarEvent::CopyAndClearDraft);
            }
            AgentInputFooterEvent::TransferAgent => {
                ctx.emit(UseAgentToolbarEvent::TransferAgent);
            }
            AgentInputFooterEvent::StartRemoteControl => {
                let scrollback_type = if self.cli_agent(ctx).is_some() {
                    SharedSessionScrollbackType::None
                } else {
                    SharedSessionScrollbackType::All
                };
                ctx.emit(UseAgentToolbarEvent::StartRemoteControl { scrollback_type });
            }
            AgentInputFooterEvent::StopRemoteControl => {
                ctx.emit(UseAgentToolbarEvent::StopRemoteControl);
            }
            AgentInputFooterEvent::OpenRichInput => {
                ctx.emit(UseAgentToolbarEvent::OpenRichInput);
            }
            AgentInputFooterEvent::HideRichInput => {
                ctx.emit(UseAgentToolbarEvent::HideRichInput);
            }
            AgentInputFooterEvent::AgentPickerClosed => {
                ctx.emit(UseAgentToolbarEvent::AgentPickerClosed);
            }
            AgentInputFooterEvent::OpenQuickInsertModal => {
                ctx.emit(UseAgentToolbarEvent::OpenQuickInsertModal);
            }
            AgentInputFooterEvent::OpenToolbarEditor(mode) => {
                ctx.emit(UseAgentToolbarEvent::OpenToolbarEditor(*mode));
            }
            // Non-CLI events are handled by Input's subscription, not here.
            _ => {}
        }
    }

    fn handle_warpify_footer_event(
        &mut self,
        event: &WarpifyFooterViewEvent,
        ctx: &mut ViewContext<Self>,
    ) {
        match event {
            WarpifyFooterViewEvent::Warpify => {
                ctx.emit(UseAgentToolbarEvent::Warpify);
            }
            WarpifyFooterViewEvent::UseAgent => {
                ctx.emit(UseAgentToolbarEvent::UseAgent);
            }
            WarpifyFooterViewEvent::Dismiss => {
                ctx.emit(UseAgentToolbarEvent::Dismiss);
            }
        }
    }

    pub(in crate::terminal) fn notify_and_notify_children(&mut self, ctx: &mut ViewContext<Self>) {
        ctx.notify();
        self.agent_input_footer.update(ctx, |_, ctx| ctx.notify());
        self.terminal_mode_footer_action_relay
            .update(ctx, |_, ctx| ctx.notify());
        self.warpify_footer_view.update(ctx, |_, ctx| ctx.notify());
        self.button.update(ctx, |_, ctx| ctx.notify());
        self.give_control_back_button
            .update(ctx, |_, ctx| ctx.notify());
        self.dismiss_button.update(ctx, |_, ctx| ctx.notify());
        self.dont_show_again_button
            .update(ctx, |_, ctx| ctx.notify());
    }

    /// Returns whether the user has dismissed this footer.
    pub fn did_user_dismiss(&self) -> bool {
        self.did_user_dismiss
    }

    fn cli_agent(&self, app: &AppContext) -> Option<CLIAgent> {
        CLIAgentSessionsModel::as_ref(app)
            .session(self.terminal_view_id)
            .map(|session| session.agent)
    }

    /// Activates the warpify footer. When active, the footer shows the
    /// warpify view instead of the CLI agent or regular "Use agent" views.
    pub(in crate::terminal) fn show_warpify(&mut self, ctx: &mut ViewContext<Self>) {
        self.warpify_footer_view.update(ctx, |view, ctx| {
            view.show(ctx);
        });
        ctx.notify();
    }

    /// Deactivates the warpify footer so it reverts to its default behavior.
    pub(in crate::terminal) fn clear_warpify(&mut self, ctx: &mut ViewContext<Self>) {
        self.warpify_footer_view.update(ctx, |view, ctx| {
            view.clear(ctx);
        });
        ctx.notify();
    }

    /// Returns whether the warpify footer is currently active.
    pub(in crate::terminal) fn is_warpify_active(&self, app: &AppContext) -> bool {
        self.warpify_footer_view.as_ref(app).is_active()
    }

    /// Returns whether there's a current CLI agent (like Claude Code).
    #[cfg(feature = "voice_input")]
    pub fn has_cli_agent(&self, app: &AppContext) -> bool {
        self.cli_agent(app).is_some()
    }
}

/// Events emitted by UseAgentToolbar.
pub enum UseAgentToolbarEvent {
    /// The footer was dismissed.
    Dismiss,
    /// Write text to the PTY (from CLI agent view).
    WriteToPty(String),
    /// Run an unchanged built-in Codex button, resolving the launcher on the target host.
    LaunchTerminalCodex(&'static str),
    /// Insert text into CLI agent rich input.
    InsertIntoRichInput(String),
    /// Toggle the code review pane (from CLI agent view).
    ToggleCodeReviewPane(CLIAgent),
    /// Toggle the file explorer (from CLI agent view).
    ToggleFileExplorer(CLIAgent),
    /// Fork the CLI agent session in this pane into a new tab.
    ForkSession,
    /// Submit a fixed prompt string to this pane's live CLI agent using the
    /// per-agent submission strategy (types the text, then presses Enter).
    SubmitTextToCliAgent(String),
    /// Copy the unsent draft without changing the composer.
    CopyDraft,
    /// Copy the unsent draft and clear it without submitting.
    CopyAndClearDraft,
    /// Continue the captured conversation in the other agent in a new tab.
    TransferAgent,
    /// Open the standalone quick-insert creator used by the terminal context menu.
    OpenQuickInsertModal,
    /// Open the unified footer-button editor for the current pane mode.
    OpenToolbarEditor(AgentToolbarEditorMode),
    /// Start remote control (one-click share without modal).
    StartRemoteControl {
        scrollback_type: SharedSessionScrollbackType,
    },
    /// Stop remote control (stop the active shared session).
    StopRemoteControl,
    /// Open the rich input editor for composing a prompt.
    OpenRichInput,
    /// Hide the rich input editor (same as Escape).
    HideRichInput,
    /// A Coordinator's agent picker closed, so focus goes back to the terminal or its box.
    AgentPickerClosed,
    /// User chose to warpify the subshell.
    Warpify,
    /// User chose to use the agent.
    UseAgent,
}

impl Entity for UseAgentToolbar {
    type Event = UseAgentToolbarEvent;
}

impl View for UseAgentToolbar {
    fn ui_name() -> &'static str {
        "UseAgentToolbar"
    }

    fn render(&self, app: &AppContext) -> Box<dyn Element> {
        // If the warpify footer is active, delegate rendering to the warpify footer view.
        if self.warpify_footer_view.as_ref(app).is_active() {
            return ChildView::new(&self.warpify_footer_view).finish();
        }

        // If a CLI agent is detected, delegate rendering to the CLI agent footer view.
        // Wrap with horizontal padding matching the terminal view padding so the footer
        // aligns consistently with the input context (which inherits terminal padding).
        if self.cli_agent(app).is_some() {
            let mut container = Container::new(ChildView::new(&self.agent_input_footer).finish())
                .with_horizontal_padding(*super::PADDING_LEFT);

            // Apply the alt screen background on this outer container so it covers
            // the horizontal padding area as well, preventing a visible color mismatch
            // between the padding and the footer content.
            let terminal_model = self.terminal_model.lock();
            if terminal_model.is_alt_screen_active() {
                if let Some(bg_color) = terminal_model.alt_screen().inferred_bg_color() {
                    container = container.with_background(bg_color);
                }
            }

            return container.finish();
        }

        let should_render_terminal_footer = {
            let terminal_model = self.terminal_model.lock();
            !terminal_model.is_alt_screen_active()
                && !terminal_model
                    .block_list()
                    .active_block()
                    .is_eligible_for_agent_handoff()
        };
        if *SessionSettings::as_ref(app).show_terminal_footer && should_render_terminal_footer {
            return Container::new(
                ChildView::new(&self.terminal_mode_footer_action_relay).finish(),
            )
            .with_horizontal_padding(*super::PADDING_LEFT)
            .finish();
        }

        let terminal_model = self.terminal_model.lock();

        let active_block = terminal_model.block_list().active_block();
        let show_give_control_back_button = active_block.is_eligible_for_agent_handoff();
        let show_dismiss_actions = active_block.requested_command_action_id().is_none();

        let mut button_row = Flex::row()
            .with_spacing(4.)
            .with_main_axis_size(MainAxisSize::Max)
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_child(
                ChildView::new(if show_give_control_back_button {
                    &self.give_control_back_button
                } else {
                    &self.button
                })
                .finish(),
            );

        if show_dismiss_actions {
            button_row = button_row
                .with_child(Expanded::new(1., Empty::new().finish()).finish())
                .with_child(ChildView::new(&self.dismiss_button).finish());

            if !show_give_control_back_button {
                button_row =
                    button_row.with_child(ChildView::new(&self.dont_show_again_button).finish());
            }
        }

        let mut container = Container::new(button_row.finish())
            .with_horizontal_padding(*super::PADDING_LEFT)
            .with_vertical_padding(4.);

        if terminal_model.is_alt_screen_active() {
            if let Some(bg_color) = terminal_model.alt_screen().inferred_bg_color() {
                container = container.with_background(bg_color);
            }
        } else if terminal_model.block_list().agent_view_state().is_inline() {
            container = container.with_background(agent_view_bg_fill(app));
        }

        container.finish()
    }
}

#[derive(Debug, Clone)]
pub enum UseAgentToolbarAction {
    Dismiss { permanently: bool },
}

impl TypedActionView for UseAgentToolbar {
    type Action = UseAgentToolbarAction;

    fn handle_action(&mut self, action: &Self::Action, ctx: &mut ViewContext<Self>) {
        let UseAgentToolbarAction::Dismiss { permanently } = action;
        self.did_user_dismiss = true;
        ctx.emit(UseAgentToolbarEvent::Dismiss);

        if *permanently {
            AISettings::handle(ctx).update(ctx, |settings, ctx| {
                if let Err(e) = settings
                    .should_render_use_agent_footer_for_user_commands
                    .set_value(false, ctx)
                {
                    report_error!(anyhow!("{e:?}")
                        .context("Failed to set `ShouldRenderUseAgentToolbarForUserCommands`"));
                }
            });
        }

        ctx.notify();
    }
}

#[derive(Clone)]
pub(super) struct AgentFooterButtonTheme {
    /// When set, enables alt-screen contrast adjustment for text and border.
    terminal_model: Option<Arc<FairMutex<TerminalModel>>>,
}

impl AgentFooterButtonTheme {
    pub fn new(terminal_model: Option<Arc<FairMutex<TerminalModel>>>) -> Self {
        Self { terminal_model }
    }

    /// Returns the inferred background colour of the alt screen, if active.
    fn inferred_alt_screen_bg(&self) -> Option<ColorU> {
        let terminal_model = self.terminal_model.as_ref()?;
        let terminal_model = terminal_model.lock();
        terminal_model
            .is_alt_screen_active()
            .then(|| terminal_model.alt_screen().inferred_bg_color())
            .flatten()
    }

    /// Picks a colour that contrasts well against `bg`, choosing between two
    /// neutral candidates.
    fn contrast_adjusted_color(
        bg: ColorU,
        default: ColorU,
        contrast: MinimumAllowedContrast,
        appearance: &Appearance,
    ) -> ColorU {
        if high_enough_contrast(default, bg, contrast) {
            default
        } else {
            pick_best_foreground_color(
                bg,
                blended_colors::neutral_2(appearance.theme()),
                blended_colors::neutral_6(appearance.theme()),
                contrast,
            )
        }
    }
}

impl ActionButtonTheme for AgentFooterButtonTheme {
    fn background(&self, hovered: bool, appearance: &Appearance) -> Option<ThemeFill> {
        if hovered {
            Some(internal_colors::fg_overlay_2(appearance.theme()))
        } else {
            None
        }
    }

    fn border(&self, appearance: &Appearance) -> Option<ColorU> {
        let color = appearance.theme().outline().into_solid();
        if let Some(bg) = self.inferred_alt_screen_bg() {
            return Some(Self::contrast_adjusted_color(
                bg,
                color,
                MinimumAllowedContrast::NonText,
                appearance,
            ));
        }
        Some(color)
    }

    fn text_color(
        &self,
        _hovered: bool,
        _background: Option<ThemeFill>,
        appearance: &Appearance,
    ) -> ColorU {
        let color = appearance
            .theme()
            .sub_text_color(appearance.theme().surface_1())
            .into_solid();

        // If rendered in the alt screen, the footer is rendered with the inferred background color
        // of the alt screen output grid (if there is one). In such cases, we have to ensure that
        // the text within the footer is high-contrast enough to be legible, since the background
        // color can essentially be anything.
        if let Some(bg) = self.inferred_alt_screen_bg() {
            return Self::contrast_adjusted_color(
                bg,
                color,
                MinimumAllowedContrast::Text,
                appearance,
            );
        }
        color
    }
}

/// Who is typing into an agent through [`TerminalView::local_control_send_agent_text`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AgentSendOrigin {
    /// The local control CLI, which works only while the user has local control on.
    LocalControl,
    /// Clinch itself, such as the continue after a restart or auto-coordinate, which does not
    /// depend on the user's local control setting.
    Clinch,
}

impl AgentSendOrigin {
    fn allowed(self, app: &AppContext) -> bool {
        match self {
            AgentSendOrigin::Clinch => true,
            // Builds without the control CLI never register its settings.
            AgentSendOrigin::LocalControl => {
                app.has_singleton_model::<crate::settings::LocalControlSettings>()
                    && crate::settings::LocalControlSettings::as_ref(app).is_enabled()
            }
        }
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;
