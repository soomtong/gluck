use crate::ask::cache::{AnswerCache, CachedAnswer};
use crate::ask::context::{self as ask_context, AskContext};
use crate::ask::panel::AskPanel;
use crate::ask::prompt::{self, Detail};
use crate::ask::provider::{self, Endpoint};
use crate::ask::ChatRequest;
use crate::config::Config;
use crate::git::cache::{DiffCache, TreeCache};
use crate::git::commit::CommitInfo;
use crate::git::repo::GitRepo;
use crate::git::store::CommitStore;
use crate::git::tree::{is_binary_blob, read_blob, EntryKind};
use crate::highlight::HighlightEngine;
use crate::mode::{
    Action, DiffState, FileHistory, KeyBindings, Mode, PickState, SearchState, ViewState,
};
use crate::search::modal_state::SemanticSearchModal;
use crate::search::SearchEngine;
use crate::search::SearchOutcome;
use crate::selection::{ContentRows, ContentTarget, Selection};
use crate::theme::Palette;
use crate::ui;
use anyhow::Result;
use crossterm::event::KeyCode;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::Frame;
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub enum IndexMessage {
    Progress(String),
    Done(Result<(), String>),
}

pub enum EngineMessage {
    Progress(String),
    Ready(Box<SearchEngine>),
    Failed(String),
}

pub const HEAD_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// How long j/k navigation must settle on a file before its content is
/// loaded and highlighted. Held-down keys repeat faster than this, so
/// skipped-over files are never loaded.
pub const VIEW_LOAD_DEBOUNCE: Duration = Duration::from_millis(60);

/// Files larger than this skip tree-sitter highlighting and render as plain
/// text — parsing multi-hundred-KB sources blocks the UI thread.
const MAX_HIGHLIGHT_BYTES: usize = 256 * 1024;

const MOUSE_WHEEL_LINES: usize = 3;
const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// LRU cache of rendered file contents keyed by (commit, path), so moving
/// back and forth over already-viewed files is instant.
pub struct FileContentCache {
    entries: HashMap<(git2::Oid, String), crate::mode::FileContent>,
    order: VecDeque<(git2::Oid, String)>,
    max_size: usize,
}

impl FileContentCache {
    pub fn new(max_size: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_size,
        }
    }

    pub fn get(&mut self, key: &(git2::Oid, String)) -> Option<crate::mode::FileContent> {
        if !self.entries.contains_key(key) {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        self.entries.get(key).cloned()
    }

    pub fn insert(&mut self, key: (git2::Oid, String), content: crate::mode::FileContent) {
        if self.entries.len() >= self.max_size {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key.clone(), content);
        self.order.push_back(key);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }
}

pub struct App {
    pub mode: Mode,
    pub repo: GitRepo,
    pub store: CommitStore,
    pub diff_cache: DiffCache,
    pub tree_cache: TreeCache,
    pub keybindings: KeyBindings,
    pub should_quit: bool,
    pub debug_overlay: bool,
    pub highlight: HighlightEngine,
    pub palette: Palette,
    pub theme_name: String,
    pub config: Config,
    pub saved_search: SearchState,
    pub search_modal: SemanticSearchModal,
    pub search_engine: Option<SearchEngine>,
    pub search_tx: Option<mpsc::Sender<String>>,
    pub search_rx: Option<mpsc::Receiver<SearchOutcome>>,
    pub search_pending: bool,
    pub engine_error: Option<String>,
    pub needs_clear: bool,
    pub index_rx: Option<mpsc::Receiver<IndexMessage>>,
    pub engine_rx: Option<mpsc::Receiver<EngineMessage>>,
    pub last_head: Option<(git2::Oid, String)>,
    pub repo_changed: bool,
    pub last_head_check: Instant,
    pub content_cache: FileContentCache,
    /// Old/new blob highlights for the selected Diff file (Advanced diff
    /// color); see `ensure_diff_highlight`.
    pub diff_highlight: Option<crate::mode::DiffHighlight>,
    pub pending_view_load: Option<Instant>,
    /// History j/k: the selected entry's diff loads after the same
    /// VIEW_LOAD_DEBOUNCE quiet period (see `tick_pending_history_load`).
    pub pending_history_load: Option<Instant>,
    // Panel geometry captured at render time for mouse hit-testing.
    pub view_tree_area: Option<Rect>,
    pub view_content_area: Option<Rect>,
    pub view_tree_offset: usize,
    pub pick_list_area: Option<Rect>,
    pub pick_list_offset: usize,
    pub pick_files_offset: usize,
    /// History panel commit list (Diff `H`).
    pub history_list_area: Option<Rect>,
    pub history_list_offset: usize,
    last_click: Option<(Instant, usize)>,
    // Ask (LLM explain): drawer state, its rect, the content pane's row
    // map (captured at render time) and the mouse selection over it.
    pub ask_panel: AskPanel,
    pub ask_panel_area: Option<Rect>,
    pub content_rows: Option<ContentRows>,
    pub selection: Option<Selection>,
    last_ask: Option<(String, Endpoint, ChatRequest)>,
    pub ask_cache: AnswerCache,
    /// Text waiting to be written to the terminal clipboard (OSC 52). The
    /// main loop flushes it outside `draw` so the sequence never lands in
    /// the middle of a frame.
    pub pending_clipboard: Option<String>,
    /// Short-lived footer message (e.g. "copied 3 lines").
    notice: Option<(String, Instant)>,
}

/// How long a footer notice stays visible.
pub const NOTICE_TTL: Duration = Duration::from_secs(2);

impl App {
    pub fn new(repo: GitRepo, config: Config) -> Result<Self> {
        let last_head = repo.head_info();
        let store = CommitStore::new(&repo, 200)?;
        let pick_state = PickState::new(store.loaded.clone());
        let theme_name = config.theme.name.clone();
        let palette = crate::theme::resolve_palette(Some(&theme_name));
        let mut app = Self {
            mode: Mode::Pick(pick_state),
            repo,
            store,
            diff_cache: DiffCache::new(64),
            tree_cache: TreeCache::new(32),
            keybindings: KeyBindings::default_bindings(),
            should_quit: false,
            debug_overlay: false,
            highlight: HighlightEngine::new(),
            palette,
            theme_name,
            config,
            saved_search: SearchState::Idle { query: None },
            search_modal: SemanticSearchModal::new(),
            search_engine: None,
            search_tx: None,
            search_rx: None,
            search_pending: false,
            engine_error: None,
            needs_clear: false,
            index_rx: None,
            engine_rx: None,
            last_head,
            repo_changed: false,
            last_head_check: Instant::now(),
            content_cache: FileContentCache::new(32),
            diff_highlight: None,
            pending_view_load: None,
            pending_history_load: None,
            view_tree_area: None,
            view_content_area: None,
            view_tree_offset: 0,
            pick_list_area: None,
            pick_list_offset: 0,
            pick_files_offset: 0,
            history_list_area: None,
            history_list_offset: 0,
            last_click: None,
            ask_panel: AskPanel::new(),
            ask_panel_area: None,
            content_rows: None,
            selection: None,
            last_ask: None,
            ask_cache: AnswerCache::new(crate::ask::cache::DEFAULT_CAPACITY),
            pending_clipboard: None,
            notice: None,
        };
        app.highlight.set_theme(app.palette.to_highlight_map());
        app.update_pick_diff();
        app.try_preload_engine();
        Ok(app)
    }

    pub fn render(&mut self, frame: &mut Frame) {
        if self
            .selection
            .as_ref()
            .is_some_and(|s| Some(&s.target) != self.content_target().as_ref())
        {
            self.selection = None;
        }
        if matches!(self.mode, Mode::Pick(_)) {
            self.content_rows = None;
            self.ask_panel_area = None;
            ui::pick::render_pick(frame, frame.area(), self);
        } else if matches!(self.mode, Mode::View(_)) {
            ui::view::render_view(frame, frame.area(), self);
        } else {
            ui::diff::render_diff(frame, frame.area(), self);
        }

        if self.search_modal.is_open() {
            if let Some(offset) = ui::search_modal::render_search_modal(frame, self) {
                self.search_modal.list_offset = offset;
            }
        }

        if self.debug_overlay {
            self.render_debug_overlay(frame);
        }
    }

    fn render_debug_overlay(&self, frame: &mut Frame) {
        use ratatui::layout::Rect;
        use ratatui::style::Style;
        use ratatui::widgets::Paragraph;

        let mode_name = match &self.mode {
            Mode::Pick(_) => "Pick",
            Mode::View(_) => "View",
            Mode::Diff(_) => "Diff",
        };

        let info = match &self.mode {
            Mode::Pick(s) => format!(
                "Mode: {} | Selected: {} | Loaded: {} | Filtered: {} | Exhausted: {}",
                mode_name,
                s.selected,
                s.commits.len(),
                s.filtered_indices.len(),
                self.store.exhausted,
            ),
            Mode::View(s) => format!(
                "Mode: {} | File: {} | Files: {} | Scroll: {} | Wrap: {}",
                mode_name,
                s.selected_file,
                s.tree.len(),
                s.scroll,
                self.config.ui.word_wrap,
            ),
            Mode::Diff(s) => format!(
                "Mode: {} | File: {} | Files: {} | Side-by-side: {} | Wrap: {}",
                mode_name,
                s.selected_file,
                s.diff_result.files.len(),
                s.side_by_side,
                self.config.ui.word_wrap,
            ),
        };

        let area = Rect::new(frame.area().width.saturating_sub(50), 0, 50, 1);
        let debug = Paragraph::new(info).style(Style::new().on_dark_gray().yellow());
        frame.render_widget(debug, area);
    }

    pub fn handle_key(&mut self, code: KeyCode) {
        // 'i'/'I' should only trigger reindex while the modal is in Loading state
        // (per the modal state machine). Capture this before handle_key advances state.
        let was_loading = matches!(
            self.search_modal.state,
            crate::search::modal_state::ModalState::Loading { .. }
        );
        if self.search_modal.handle_key(code) {
            if code == KeyCode::Enter {
                self.select_search_result();
            } else if was_loading && matches!(code, KeyCode::Char('I') | KeyCode::Char('i')) {
                self.force_rebuild_index();
            }
            if self.search_modal.is_open() {
                self.run_semantic_search();
            }
            return;
        }

        let is_searching = matches!(&self.mode, Mode::Pick(p) if matches!(p.search, crate::mode::SearchState::Active { .. }));
        if is_searching {
            self.handle_search_input(code);
            return;
        }

        if self.ask_panel.is_open() {
            // In Diff j/k scroll content, so with the panel open they scroll
            // the answer instead; View still needs j/k for the tree.
            let diff = matches!(self.mode, Mode::Diff(_));
            match code {
                KeyCode::Char('k') if diff => {
                    self.ask_panel.scroll_up(1);
                    return;
                }
                KeyCode::Char('j') if diff => {
                    self.ask_panel.scroll_down(1);
                    return;
                }
                KeyCode::Esc => {
                    self.ask_panel.close();
                    return;
                }
                KeyCode::Char('[') => {
                    self.ask_panel.scroll_up(self.ask_panel.page());
                    return;
                }
                KeyCode::Char(']') => {
                    self.ask_panel.scroll_down(self.ask_panel.page());
                    return;
                }
                KeyCode::Char('r') => {
                    self.retry_ask();
                    return;
                }
                _ => {}
            }
        }
        if code == KeyCode::Esc && self.selection.take().is_some() {
            return;
        }

        if code == KeyCode::Esc {
            if let Mode::Pick(state) = &mut self.mode {
                if let SearchState::Idle { query: Some(_) } = &state.search {
                    state.search = SearchState::Idle { query: None };
                    state.update_filter("");
                    self.saved_search = SearchState::Idle { query: None };
                    self.update_pick_diff();
                    return;
                }
            }
        }

        // History panel: j/k and ↑/↓ move through the file's commits; Esc
        // returns to the diff it was opened from, L opens the selected
        // commit's full diff. File navigation, the layout toggle and
        // mode switches don't apply to a single-file history.
        if self.in_history() {
            match code {
                KeyCode::Esc => {
                    self.close_history();
                    return;
                }
                KeyCode::Char('L') => {
                    self.history_to_commit_diff();
                    return;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.history_move(true);
                    return;
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.history_move(false);
                    return;
                }
                KeyCode::Char('h' | 'l' | 'H' | 'v')
                | KeyCode::Left
                | KeyCode::Right
                | KeyCode::Tab => return,
                _ => {}
            }
        }

        // Diff mode: h/l and ←/→ navigate files; j/k scroll the diff one
        // line, ↑/↓ page like J/K; H opens the selected file's history.
        // With the Ask panel open j/k went to it above.
        if matches!(self.mode, Mode::Diff(_)) {
            match code {
                KeyCode::Char('H') => {
                    self.open_history();
                    return;
                }
                KeyCode::Down => {
                    self.page_down();
                    return;
                }
                KeyCode::Up => {
                    self.page_up();
                    return;
                }
                KeyCode::Char('j') => {
                    self.scroll_diff(1, true);
                    return;
                }
                KeyCode::Char('k') => {
                    self.scroll_diff(1, false);
                    return;
                }
                KeyCode::Char('h') | KeyCode::Left => {
                    self.move_up();
                    return;
                }
                KeyCode::Char('l') | KeyCode::Right => {
                    self.move_down();
                    return;
                }
                _ => {}
            }
        }

        // View mode: h/l fold/unfold the selected directory. On files they
        // keep their default bindings (Back / open). H/L jump the tree
        // selection between changed (*-marked) files; J/K keep paging.
        if matches!(self.mode, Mode::View(_)) {
            match code {
                KeyCode::Char('h') if self.view_fold_or_parent() => return,
                KeyCode::Char('l') if self.view_unfold_or_first_child() => return,
                KeyCode::Char('L') | KeyCode::Right => {
                    self.view_jump_change(true);
                    return;
                }
                KeyCode::Char('H') | KeyCode::Left => {
                    self.view_jump_change(false);
                    return;
                }
                _ => {}
            }
        }

        let Some(action) = self.keybindings.resolve(code) else {
            return;
        };
        match action {
            Action::Quit => self.should_quit = true,
            Action::Search => self.start_search(),
            Action::SemanticSearch => self.open_semantic_search(),
            Action::ForceIndex => self.force_rebuild_index(),
            Action::MoveDown => self.move_down(),
            Action::MoveUp => self.move_up(),
            Action::Enter => self.enter(),
            Action::Back => self.back(),
            Action::ToggleView => self.toggle_view(),
            Action::SwitchMode => self.switch_mode(),
            Action::PageDown => self.page_down(),
            Action::PageUp => self.page_up(),
            Action::ToggleGitignore => self.toggle_gitignore(),
            Action::ScrollDown => self.scroll_down(),
            Action::ScrollUp => self.scroll_up(),
            Action::ToggleWrap => self.toggle_wrap(),
            Action::ToggleDiffColor => self.toggle_diff_color(),
            Action::Ask => self.ask(None),
            Action::AskDeep => self.ask(Some(Detail::Deep)),
            Action::CopySelection => self.copy_selection(),
        }
    }

    pub fn handle_ctrl_key(&mut self, code: KeyCode) {
        if self.search_modal.is_open() {
            match code {
                KeyCode::Char('c') => self.search_modal.close(),
                KeyCode::Char('n') => self.search_modal.move_down(),
                KeyCode::Char('p') => self.search_modal.move_up(),
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Char('c') => self.should_quit = true,
            KeyCode::Char('d') => self.debug_overlay = !self.debug_overlay,
            KeyCode::Char('n') => self.prev_commit(),
            KeyCode::Char('p') => self.next_commit(),
            KeyCode::Char('t') => self.next_theme(),
            KeyCode::Char('f') => self.pick_page_down(),
            KeyCode::Char('b') => self.pick_page_up(),
            _ => {}
        }
    }

    pub fn handle_mouse(&mut self, ev: crossterm::event::MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        if self.search_modal.is_open() {
            return;
        }
        // The rect is from the last frame that drew the panel; ignore it
        // once the panel is closed (e.g. after returning to Pick).
        let in_panel =
            self.ask_panel.is_open() && rect_contains(self.ask_panel_area, ev.column, ev.row);
        match ev.kind {
            MouseEventKind::ScrollDown if in_panel => self.ask_panel.scroll_down(MOUSE_WHEEL_LINES),
            MouseEventKind::ScrollUp if in_panel => self.ask_panel.scroll_up(MOUSE_WHEEL_LINES),
            MouseEventKind::ScrollDown => self.mouse_scroll(ev.column, ev.row, true),
            MouseEventKind::ScrollUp => self.mouse_scroll(ev.column, ev.row, false),
            MouseEventKind::Down(MouseButton::Left) if in_panel => {}
            MouseEventKind::Down(MouseButton::Left) => self.mouse_press(ev.column, ev.row),
            MouseEventKind::Drag(MouseButton::Left) => self.selection_drag(ev.column, ev.row),
            MouseEventKind::Up(MouseButton::Left) => self.selection_release(),
            _ => {}
        }
    }

    /// What the content pane currently shows; a selection is only valid
    /// while this stays the same.
    fn content_target(&self) -> Option<ContentTarget> {
        match &self.mode {
            Mode::View(s) => s.selected_entry().map(|e| ContentTarget::View {
                commit: s.commit.id,
                path: e.path.clone(),
            }),
            Mode::Diff(s) => Some(ContentTarget::Diff {
                to: s.to.id,
                file: s.selected_file,
                side_by_side: s.side_by_side,
            }),
            Mode::Pick(_) => None,
        }
    }

    /// Left press: starts a selection in the content pane, otherwise a
    /// regular click (tree/list row).
    fn mouse_press(&mut self, col: u16, row: u16) {
        if !self.selection_press(col, row) {
            self.mouse_click(col, row);
        }
    }

    /// Left press inside the content pane starts a selection. Returns
    /// false when the press is elsewhere (tree, list) so normal click
    /// handling runs.
    fn selection_press(&mut self, col: u16, row: u16) -> bool {
        let Some(rows) = &self.content_rows else {
            return false;
        };
        if !rows.contains(col, row) || Some(&rows.target) != self.content_target().as_ref() {
            return false;
        }
        self.selection = rows.line_at(row).map(|line| Selection {
            target: rows.target.clone(),
            side: rows.side_at(col),
            anchor: line,
            head: line,
            dragging: true,
            moved: false,
        });
        true
    }

    fn selection_drag(&mut self, _col: u16, row: u16) {
        let (Some(sel), Some(rows)) = (&mut self.selection, &self.content_rows) else {
            return;
        };
        if !sel.dragging || sel.target != rows.target {
            return;
        }
        if let Some(line) = rows.line_at(row) {
            sel.head = line;
            sel.moved = true;
        }
    }

    /// A press released without dragging is a plain click: it clears the
    /// selection instead of selecting one line.
    fn selection_release(&mut self) {
        match &mut self.selection {
            Some(sel) if sel.dragging && !sel.moved => self.selection = None,
            Some(sel) if sel.dragging => {
                sel.dragging = false;
                if self.config.ui.copy_on_select {
                    self.copy_selection();
                }
            }
            Some(sel) => sel.dragging = false,
            None => {}
        }
    }

    /// `y` / drag release: queue the selected lines for the clipboard.
    fn copy_selection(&mut self) {
        if !matches!(self.mode, Mode::View(_) | Mode::Diff(_)) {
            return;
        }
        match self.selected_text() {
            Some((text, n)) if !text.is_empty() => {
                let unit = if n == 1 { "line" } else { "lines" };
                self.set_notice(format!("copied {n} {unit}"));
                self.pending_clipboard = Some(text);
            }
            Some(_) => self.set_notice("nothing to copy on this side".into()),
            None => self.set_notice("drag over lines to select, then y".into()),
        }
    }

    /// Selected content as plain text plus its line count; None without a
    /// current selection.
    pub fn selected_text(&self) -> Option<(String, usize)> {
        let target = self.content_target();
        let sel = self
            .selection
            .as_ref()
            .filter(|s| Some(&s.target) == target.as_ref())?;
        let (lo, hi) = sel.bounds();
        match &self.mode {
            Mode::View(state) => {
                let crate::mode::FileContent::Text { raw, .. } = &state.file_content else {
                    return None;
                };
                let text = crate::selection::file_lines_text(raw, lo, hi);
                let n = if text.is_empty() {
                    0
                } else {
                    text.lines().count()
                };
                Some((text, n))
            }
            Mode::Diff(state) => {
                let file = state.diff_result.files.get(state.selected_file)?;
                let indices = if state.side_by_side {
                    ui::diff::aligned_to_file_indices(&file.lines, lo, hi, sel.side)
                } else {
                    (lo..=hi.min(file.lines.len().saturating_sub(1))).collect()
                };
                let text = crate::selection::diff_lines_text(&file.lines, &indices, sel.side);
                let n = if text.is_empty() {
                    0
                } else {
                    text.lines().count()
                };
                Some((text, n))
            }
            Mode::Pick(_) => None,
        }
    }

    pub fn set_notice(&mut self, msg: String) {
        self.notice = Some((msg, Instant::now()));
    }

    /// The footer notice while it is fresh.
    pub fn notice(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|(_, at)| at.elapsed() < NOTICE_TTL)
            .map(|(m, _)| m.as_str())
    }

    /// Whether a notice is still showing, so the loop wakes to clear it.
    pub fn notice_pending(&self) -> bool {
        self.notice.is_some()
    }

    /// Drop the notice once it has expired.
    pub fn expire_notice(&mut self) {
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| at.elapsed() >= NOTICE_TTL)
        {
            self.notice = None;
        }
    }

    /// `a`/`A` in View/Diff: explain the selection if there is one, else
    /// the visible page. `detail` overrides `[ask].detail`.
    fn ask(&mut self, detail: Option<Detail>) {
        if !matches!(self.mode, Mode::View(_) | Mode::Diff(_)) {
            return;
        }
        // Until a new request starts, `r` would replay the previous one —
        // possibly for another file — so forget it on any failure below.
        self.last_ask = None;
        let cfg = &self.config.ask;
        let detail = detail.unwrap_or(cfg.detail);
        let ctx = match self.build_ask_context() {
            Ok(ctx) => ctx,
            Err(msg) => {
                self.ask_panel.fail("ask".into(), String::new(), msg);
                return;
            }
        };
        // Tests must never reach a real provider through the shell env.
        let endpoint = provider::resolve_with(cfg, |k| {
            if cfg!(test) {
                None
            } else {
                std::env::var(k).ok()
            }
        });
        let endpoint = match endpoint {
            Ok(e) => e,
            Err(e) => {
                let mut hint = provider::setup_hint(&e);
                if let Some(load_err) = &self.config.load_error {
                    hint = format!("config file not loaded: {load_err}\n\n{hint}");
                }
                self.ask_panel.fail(ctx.title(), String::new(), hint);
                return;
            }
        };
        let request = ChatRequest {
            messages: prompt::build_messages(&ctx, cfg, detail),
            max_tokens: prompt::max_tokens(cfg, detail),
            temperature: (cfg.temperature >= 0.0).then_some(cfg.temperature),
        };
        let title = match detail {
            Detail::Deep => format!("{} · deep", ctx.title()),
            _ => ctx.title(),
        };
        self.start_ask(title, endpoint, request, false);
    }

    /// Serve an identical earlier request from the answer cache unless
    /// `force` (retry), else stream a fresh answer.
    fn start_ask(&mut self, title: String, endpoint: Endpoint, request: ChatRequest, force: bool) {
        let key = AnswerCache::key(&endpoint, &request);
        let hit = if force { None } else { self.ask_cache.get(key) };
        if let Some(hit) = hit {
            tracing::info!(target: "ask", "ask {} served from cache", title);
            self.ask_panel
                .show_cached(title.clone(), endpoint.label(), hit.text, hit.truncated);
            self.ask_panel.rendered = self.highlight.highlight(&self.ask_panel.text, "ask.md");
        } else {
            tracing::info!(target: "ask", "ask {} via {}", title, endpoint.label());
            let rx = crate::ask::spawn_ask(endpoint.clone(), request.clone());
            self.ask_panel.start(title.clone(), endpoint.label(), rx);
            self.ask_panel.cache_key = Some(key);
        }
        self.last_ask = Some((title, endpoint, request));
    }

    /// `r`: always re-request, refreshing the cached answer. After a
    /// failed ask there is no request to replay, so ask about the current
    /// screen again instead.
    fn retry_ask(&mut self) {
        match self.last_ask.clone() {
            Some((title, endpoint, request)) => self.start_ask(title, endpoint, request, true),
            None => self.ask(None),
        }
    }

    fn build_ask_context(&self) -> Result<AskContext, String> {
        let cfg = &self.config.ask;
        let target = self.content_target();
        let selection = self
            .selection
            .as_ref()
            .filter(|s| Some(&s.target) == target.as_ref())
            .map(|s| (s.bounds(), s.side));
        let visible = self
            .content_rows
            .as_ref()
            .filter(|r| Some(&r.target) == target.as_ref())
            .and_then(|r| r.visible_bounds());

        match &self.mode {
            Mode::Diff(state) => {
                let file = state
                    .diff_result
                    .files
                    .get(state.selected_file)
                    .ok_or("no file in this diff")?;
                // Logical lines are aligned pairs in side-by-side mode.
                let to_file_lines = |lo: usize, hi: usize, side| -> Vec<usize> {
                    if state.side_by_side {
                        ui::diff::aligned_to_file_indices(&file.lines, lo, hi, side)
                    } else {
                        (lo..=hi).collect()
                    }
                };
                if let Some(((lo, hi), side)) = selection {
                    let indices = to_file_lines(lo, hi, side);
                    if indices.is_empty() {
                        return Err("the selection has no code on this side".into());
                    }
                    Ok(ask_context::diff_selection(
                        &state.to,
                        file,
                        &indices,
                        side,
                        cfg.extra_context_lines,
                        cfg.max_context_chars,
                    ))
                } else {
                    let (lo, hi) = visible.ok_or("nothing visible to explain")?;
                    Ok(ask_context::diff_page(
                        &state.to,
                        file,
                        &to_file_lines(lo, hi, None),
                        cfg.max_context_chars,
                    ))
                }
            }
            Mode::View(state) => {
                let crate::mode::FileContent::Text { raw, .. } = &state.file_content else {
                    return Err("open a text file first".into());
                };
                let path = state
                    .selected_entry()
                    .map(|e| e.path.clone())
                    .ok_or("no file selected")?;
                if let Some(((lo, hi), _)) = selection {
                    Ok(ask_context::file_selection(
                        &state.commit,
                        &path,
                        raw,
                        lo..hi + 1,
                        cfg.extra_context_lines,
                        cfg.max_context_chars,
                    ))
                } else {
                    let (lo, hi) = visible.ok_or("nothing visible to explain")?;
                    let changed = state.changed_paths.contains(&path);
                    Ok(ask_context::file_page(
                        &state.commit,
                        &path,
                        raw,
                        lo..hi + 1,
                        changed,
                        cfg.max_context_chars,
                    ))
                }
            }
            Mode::Pick(_) => Err("ask works in View and Diff modes".into()),
        }
    }

    pub fn ask_streaming(&self) -> bool {
        self.ask_panel.is_streaming()
    }

    /// Pull streamed deltas; once done, highlight the answer as Markdown
    /// and cache it. Failed or abandoned streams are never cached.
    pub fn drain_ask_messages(&mut self) {
        if self.ask_panel.drain() {
            self.ask_panel.rendered = self.highlight.highlight(&self.ask_panel.text, "ask.md");
            if let Some(key) = self.ask_panel.cache_key.take() {
                self.ask_cache.insert(
                    key,
                    CachedAnswer {
                        text: self.ask_panel.text.clone(),
                        truncated: self.ask_panel.truncated,
                    },
                );
            }
        }
    }

    fn mouse_scroll(&mut self, col: u16, row: u16, down: bool) {
        match &self.mode {
            Mode::View(_) => {
                if rect_contains(self.view_tree_area, col, row) {
                    if down {
                        self.move_down();
                    } else {
                        self.move_up();
                    }
                } else if let Mode::View(state) = &mut self.mode {
                    if down {
                        let max_scroll = state.line_count().saturating_sub(1);
                        state.scroll = (state.scroll + MOUSE_WHEEL_LINES).min(max_scroll);
                    } else {
                        state.scroll = state.scroll.saturating_sub(MOUSE_WHEEL_LINES);
                    }
                }
            }
            Mode::Pick(_) => {
                if down {
                    self.move_down();
                } else {
                    self.move_up();
                }
            }
            Mode::Diff(_)
                if self.in_history() && rect_contains(self.history_list_area, col, row) =>
            {
                self.history_move(down);
            }
            Mode::Diff(_) => {
                if let Mode::Diff(state) = &mut self.mode {
                    if down {
                        state.scroll = (state.scroll + MOUSE_WHEEL_LINES).min(state.max_scroll());
                    } else {
                        state.scroll = state.scroll.saturating_sub(MOUSE_WHEEL_LINES);
                    }
                }
            }
        }
    }

    fn mouse_click(&mut self, col: u16, row: u16) {
        match &self.mode {
            Mode::View(_) => {
                if let Some(idx) =
                    list_row_index(self.view_tree_area, self.view_tree_offset, col, row)
                {
                    self.view_tree_click(idx);
                }
            }
            Mode::Pick(_) => {
                if let Some(idx) =
                    list_row_index(self.pick_list_area, self.pick_list_offset, col, row)
                {
                    self.pick_click(idx);
                }
            }
            Mode::Diff(_) => {
                if !self.in_history() {
                    return;
                }
                if let Some(idx) =
                    list_row_index(self.history_list_area, self.history_list_offset, col, row)
                {
                    self.history_select(idx);
                }
            }
        }
    }

    /// Click in the file tree: select the entry; directories toggle their
    /// fold, files load.
    fn view_tree_click(&mut self, idx: usize) {
        {
            let Mode::View(state) = &mut self.mode else {
                return;
            };
            if idx >= state.visible.len() {
                return;
            }
            state.selected_file = idx;
            state.toggle_fold();
        }
        self.request_view_file_load();
    }

    /// Click in the commit list: select; a double-click opens View mode.
    fn pick_click(&mut self, idx: usize) {
        let double = self
            .last_click
            .take()
            .is_some_and(|(t, i)| i == idx && t.elapsed() < DOUBLE_CLICK_WINDOW);
        {
            let Mode::Pick(state) = &mut self.mode else {
                return;
            };
            if idx >= state.filtered_indices.len() {
                return;
            }
            state.selected = idx;
        }
        self.prefetch_if_near_end();
        self.update_pick_diff();
        if double {
            self.enter();
        } else {
            self.last_click = Some((Instant::now(), idx));
        }
    }

    fn start_search(&mut self) {
        if let Mode::Pick(state) = &mut self.mode {
            state.search = crate::mode::SearchState::Active {
                input: String::new(),
            };
        }
    }

    fn handle_search_input(&mut self, code: KeyCode) {
        use crate::mode::SearchState;
        let query = {
            let Mode::Pick(state) = &mut self.mode else {
                return;
            };
            match code {
                KeyCode::Esc | KeyCode::Enter => {
                    let query = match &state.search {
                        SearchState::Active { input } if !input.is_empty() => Some(input.clone()),
                        _ => None,
                    };
                    state.search = SearchState::Idle { query };
                    None
                }
                KeyCode::Backspace => {
                    if let SearchState::Active { input } = &mut state.search {
                        input.pop();
                        Some(input.clone())
                    } else {
                        None
                    }
                }
                KeyCode::Char(c) => {
                    if let SearchState::Active { input } = &mut state.search {
                        input.push(c);
                        Some(input.clone())
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(q) = query {
            if let Mode::Pick(state) = &mut self.mode {
                state.update_filter(&q);
            }
        }
        self.update_pick_diff();
    }

    fn prefetch_if_near_end(&mut self) {
        if self.store.exhausted {
            return;
        }
        let (commit_idx, total) = match &self.mode {
            Mode::Pick(state) => {
                let absolute_idx = state
                    .filtered_indices
                    .get(state.selected)
                    .copied()
                    .unwrap_or(0);
                (absolute_idx, state.commits.len())
            }
            _ => return,
        };
        if commit_idx + 50 >= total {
            let _ = self.store.load_batch(&self.repo);
            if let Mode::Pick(state) = &mut self.mode {
                let prev_selected = state.selected;
                state.commits = self.store.loaded.clone();
                let query = state.query().map(|s| s.to_string());
                if let Some(q) = query {
                    state.update_filter(&q);
                    state.selected = state
                        .filtered_indices
                        .iter()
                        .position(|&i| i == prev_selected)
                        .unwrap_or(0);
                } else {
                    state.filtered_indices = (0..state.commits.len()).collect();
                    state.selected = prev_selected;
                }
            }
        }
    }

    fn move_down(&mut self) {
        match &mut self.mode {
            Mode::Pick(state) => {
                let max = state.filtered_indices.len().saturating_sub(1);
                state.selected = state.selected.saturating_add(1).min(max);
            }
            Mode::View(state) => {
                let max = state.visible.len().saturating_sub(1);
                state.selected_file = state.selected_file.saturating_add(1).min(max);
                self.request_view_file_load();
            }
            Mode::Diff(state) => {
                let max = state.diff_result.files.len().saturating_sub(1);
                let prev = state.selected_file;
                state.selected_file = state.selected_file.saturating_add(1).min(max);
                if state.selected_file != prev {
                    state.scroll = 0;
                }
            }
        }
        if matches!(&self.mode, Mode::Pick(_)) {
            self.prefetch_if_near_end();
            self.update_pick_diff();
        }
    }

    fn move_up(&mut self) {
        match &mut self.mode {
            Mode::Pick(state) => {
                state.selected = state.selected.saturating_sub(1);
                self.update_pick_diff();
            }
            Mode::View(state) => {
                state.selected_file = state.selected_file.saturating_sub(1);
                self.request_view_file_load();
            }
            Mode::Diff(state) => {
                let prev = state.selected_file;
                state.selected_file = state.selected_file.saturating_sub(1);
                if state.selected_file != prev {
                    state.scroll = 0;
                }
            }
        }
    }

    fn enter(&mut self) {
        match &self.mode {
            Mode::Pick(state) => {
                self.saved_search = state.search.clone();
                if let Some(&idx) = state.filtered_indices.get(state.selected) {
                    let commit = state.commits[idx].clone();
                    self.mode = Mode::View(self.make_view_state(commit));
                    self.view_tree_offset = 0;
                    self.load_view_file();
                }
            }
            Mode::View(_) => {
                let toggled = match &mut self.mode {
                    Mode::View(state) => state.toggle_fold(),
                    _ => false,
                };
                if !toggled {
                    self.load_view_file();
                }
            }
            Mode::Diff(_) => {}
        }
    }

    /// 'h' in View mode: collapse the selected expanded directory, or jump
    /// to the parent of an already-collapsed one. Returns false (falls
    /// through to Back) on files and top-level collapsed directories.
    fn view_fold_or_parent(&mut self) -> bool {
        let handled = {
            let Mode::View(state) = &mut self.mode else {
                return false;
            };
            let Some(entry) = state.selected_entry() else {
                return false;
            };
            if !matches!(entry.kind, EntryKind::Directory) {
                return false;
            }
            let path = entry.path.clone();
            if !state.collapsed.contains(&path) {
                state.collapsed.insert(path.clone());
                state.rebuild_visible();
                state.select_visible_path(&path);
                true
            } else {
                state.select_parent()
            }
        };
        if handled {
            self.request_view_file_load();
        }
        handled
    }

    /// 'l' in View mode: expand the selected collapsed directory, or step
    /// into the first child of an expanded one. Returns false on files so
    /// the default Enter binding opens them.
    fn view_unfold_or_first_child(&mut self) -> bool {
        let handled = {
            let Mode::View(state) = &mut self.mode else {
                return false;
            };
            let Some(entry) = state.selected_entry() else {
                return false;
            };
            if !matches!(entry.kind, EntryKind::Directory) {
                return false;
            }
            let path = entry.path.clone();
            if state.collapsed.remove(&path) {
                state.rebuild_visible();
                state.select_visible_path(&path);
            } else {
                let next = state.selected_file + 1;
                let child_prefix = format!("{}/", path);
                if state
                    .visible_entry(next)
                    .is_some_and(|e| e.path.starts_with(&child_prefix))
                {
                    state.selected_file = next;
                }
            }
            true
        };
        if handled {
            self.request_view_file_load();
        }
        handled
    }

    /// 'L'/'H' in View mode: jump the tree selection to the next/previous
    /// changed file, expanding collapsed ancestors so it becomes visible.
    /// No-op when there is no further change in that direction.
    fn view_jump_change(&mut self, forward: bool) {
        let moved = {
            let Mode::View(state) = &mut self.mode else {
                return;
            };
            let target = if forward {
                state.next_changed_path()
            } else {
                state.prev_changed_path()
            };
            match target {
                Some(path) => state.select_path(&path),
                None => false,
            }
        };
        if moved {
            self.request_view_file_load();
        }
    }

    fn back(&mut self) {
        if self.repo_changed {
            // Deferred refresh from View/Diff: rebuild the store first so the
            // PickState below is built from the fresh commit list.
            self.apply_repo_refresh();
        }
        match &self.mode {
            Mode::View(_) | Mode::Diff(_) => {
                let (target_id, prev_diff_file) = match &self.mode {
                    Mode::View(vs) => (Some(vs.commit.id), None),
                    Mode::Diff(ds) => (Some(ds.to.id), Some(ds.selected_file)),
                    Mode::Pick(_) => (None, None),
                };

                let mut pick = PickState::new(self.store.loaded.clone());

                if let SearchState::Idle { query: Some(q) } = &self.saved_search {
                    pick.search = SearchState::Idle {
                        query: Some(q.clone()),
                    };
                    pick.update_filter(q);
                }

                if let Some(id) = target_id {
                    if let Some(full_idx) = pick.commits.iter().position(|c| c.id == id) {
                        pick.selected = pick
                            .filtered_indices
                            .iter()
                            .position(|&i| i == full_idx)
                            .unwrap_or(0);
                    }
                }

                self.mode = Mode::Pick(pick);
                self.ask_panel.close();
                self.update_pick_diff();
                // Returning from Diff: keep the Files-panel cursor where the
                // user left it (clamped, in case the diff changed size).
                if let (Some(idx), Mode::Pick(pick)) = (prev_diff_file, &mut self.mode) {
                    pick.set_diff_file(idx);
                }
            }
            Mode::Pick(_) => {}
        }
    }

    fn switch_mode(&mut self) {
        let commits = self.store.loaded.clone();
        match &self.mode {
            Mode::View(state) => {
                let current_idx = commits.iter().position(|c| c.id == state.commit.id);
                if let Some(idx) = current_idx {
                    if idx + 1 < commits.len() {
                        let from = commits[idx + 1].clone();
                        let to = commits[idx].clone();
                        let prev = state.selected_file;
                        let prev_path = state.selected_entry().map(|e| e.path.clone());
                        drop(commits);
                        let diff_result = self
                            .diff_cache
                            .get_or_compute(&self.repo, &from, &to)
                            .cloned();
                        if let Ok(diff_result) = diff_result {
                            let mut diff_state = DiffState::new(from, to, diff_result);
                            diff_state.prev_view_file = prev;
                            if let Some(ref path) = prev_path {
                                if let Some(pos) =
                                    diff_state.diff_result.files.iter().position(|f| {
                                        f.change.as_ref().is_some_and(|c| {
                                            c.new_path() == Some(path.as_str())
                                                || c.old_path() == Some(path.as_str())
                                        })
                                    })
                                {
                                    diff_state.selected_file = pos;
                                }
                            }
                            self.mode = Mode::Diff(diff_state);
                        }
                    }
                }
            }
            Mode::Diff(state) => {
                let prev = state.prev_view_file;
                if let Some(idx) = commits.iter().position(|c| c.id == state.to.id) {
                    let commit = commits[idx].clone();
                    let mut view_state = self.make_view_state(commit);
                    view_state.selected_file = prev.min(view_state.visible.len().saturating_sub(1));
                    self.mode = Mode::View(view_state);
                    self.load_view_file();
                }
            }
            Mode::Pick(state) => {
                let Some(&idx) = state.filtered_indices.get(state.selected) else {
                    return;
                };
                let commit = state.commits[idx].clone();
                let saved_search = state.search.clone();
                let selected_diff_file = state.selected_diff_file;
                let parent_info = {
                    let repository = self.repo.repository();
                    repository
                        .find_commit(commit.id)
                        .ok()
                        .and_then(|c| c.parent(0).ok())
                        .map(|p| CommitInfo::from_git_commit(&p))
                };
                let Some(parent_info) = parent_info else {
                    return;
                };
                drop(commits);
                let diff_result = self
                    .diff_cache
                    .get_or_compute(&self.repo, &parent_info, &commit)
                    .cloned();
                if let Ok(diff_result) = diff_result {
                    self.saved_search = saved_search;
                    let mut diff_state = DiffState::new(parent_info, commit, diff_result);
                    let last_file = diff_state.diff_result.files.len().saturating_sub(1);
                    diff_state.selected_file = selected_diff_file.min(last_file);
                    self.mode = Mode::Diff(diff_state);
                }
            }
        }
    }

    fn next_commit(&mut self) {
        if self.in_history() {
            self.history_move(false);
            return;
        }
        if matches!(self.mode, Mode::Pick(_)) {
            self.move_up();
            return;
        }
        let commits = self.store.loaded.clone();
        match &self.mode {
            Mode::View(s) => {
                let Some(idx) = commits.iter().position(|c| c.id == s.commit.id) else {
                    return;
                };
                if idx == 0 {
                    return;
                }
                let prev_path = self.current_view_file_path();
                let prev_collapsed = s.collapsed.clone();
                let commit = commits[idx - 1].clone();
                let mut state = self.make_view_state(commit);
                state.collapsed = prev_collapsed;
                state.rebuild_visible();
                restore_file_selection(&mut state, prev_path);
                self.mode = Mode::View(state);
                self.load_view_file();
            }
            Mode::Diff(s) => {
                let Some(idx) = commits.iter().position(|c| c.id == s.to.id) else {
                    return;
                };
                if idx == 0 {
                    return;
                }
                let prev_file = s.selected_file;
                let prev_side_by_side = s.side_by_side;
                let prev_file_path = s
                    .diff_result
                    .files
                    .get(s.selected_file)
                    .and_then(|f| f.change.as_ref().map(|c| c.path()))
                    .map(|p| p.to_string());
                let from = commits[idx].clone();
                let to = commits[idx - 1].clone();
                drop(commits);
                let diff_result = self
                    .diff_cache
                    .get_or_compute(&self.repo, &from, &to)
                    .cloned();
                if let Ok(diff_result) = diff_result {
                    let mut state = DiffState::new(from, to, diff_result);
                    state.side_by_side = prev_side_by_side;
                    state.prev_view_file = prev_file;
                    if let Some(ref path) = prev_file_path {
                        if let Some(pos) = state.diff_result.files.iter().position(|f| {
                            f.change.as_ref().is_some_and(|c| {
                                c.new_path() == Some(path.as_str())
                                    || c.old_path() == Some(path.as_str())
                            })
                        }) {
                            state.selected_file = pos;
                        }
                    }
                    self.mode = Mode::Diff(state);
                }
            }
            _ => {}
        }
    }

    fn prev_commit(&mut self) {
        if self.in_history() {
            self.history_move(true);
            return;
        }
        if matches!(self.mode, Mode::Pick(_)) {
            self.move_down();
            return;
        }
        let commits = self.store.loaded.clone();
        match &self.mode {
            Mode::View(s) => {
                let Some(idx) = commits.iter().position(|c| c.id == s.commit.id) else {
                    return;
                };
                if idx + 1 >= commits.len() {
                    return;
                }
                let prev_path = self.current_view_file_path();
                let prev_collapsed = s.collapsed.clone();
                let commit = commits[idx + 1].clone();
                let mut state = self.make_view_state(commit);
                state.collapsed = prev_collapsed;
                state.rebuild_visible();
                restore_file_selection(&mut state, prev_path);
                self.mode = Mode::View(state);
                self.load_view_file();
            }
            Mode::Diff(s) => {
                let Some(idx) = commits.iter().position(|c| c.id == s.to.id) else {
                    return;
                };
                if idx + 2 >= commits.len() {
                    return;
                }
                let prev_file = s.selected_file;
                let prev_side_by_side = s.side_by_side;
                let prev_file_path = s
                    .diff_result
                    .files
                    .get(s.selected_file)
                    .and_then(|f| f.change.as_ref().map(|c| c.path()))
                    .map(|p| p.to_string());
                let from = commits[idx + 2].clone();
                let to = commits[idx + 1].clone();
                drop(commits);
                let diff_result = self
                    .diff_cache
                    .get_or_compute(&self.repo, &from, &to)
                    .cloned();
                if let Ok(diff_result) = diff_result {
                    let mut state = DiffState::new(from, to, diff_result);
                    state.side_by_side = prev_side_by_side;
                    state.prev_view_file = prev_file;
                    if let Some(ref path) = prev_file_path {
                        if let Some(pos) = state.diff_result.files.iter().position(|f| {
                            f.change.as_ref().is_some_and(|c| {
                                c.new_path() == Some(path.as_str())
                                    || c.old_path() == Some(path.as_str())
                            })
                        }) {
                            state.selected_file = pos;
                        }
                    }
                    self.mode = Mode::Diff(state);
                }
            }
            _ => {}
        }
    }

    fn current_view_file_path(&self) -> Option<String> {
        match &self.mode {
            Mode::View(s) => s.selected_entry().map(|e| e.path.clone()),
            _ => None,
        }
    }

    fn page_down(&mut self) {
        match &mut self.mode {
            Mode::View(state) => {
                let max_scroll = state.line_count().saturating_sub(1);
                state.scroll = (state.scroll + 20).min(max_scroll);
            }
            Mode::Diff(state) => {
                state.scroll = (state.scroll + 20).min(state.max_scroll());
            }
            Mode::Pick(state) => state.next_diff_file(),
        }
    }

    fn scroll_diff(&mut self, n: usize, down: bool) {
        let Mode::Diff(state) = &mut self.mode else {
            return;
        };
        if down {
            state.scroll = (state.scroll + n).min(state.max_scroll());
        } else {
            state.scroll = state.scroll.saturating_sub(n);
        }
    }

    fn page_up(&mut self) {
        match &mut self.mode {
            Mode::View(state) => {
                state.scroll = state.scroll.saturating_sub(20);
            }
            Mode::Diff(state) => {
                state.scroll = state.scroll.saturating_sub(20);
            }
            Mode::Pick(state) => state.prev_diff_file(),
        }
    }

    fn scroll_down(&mut self) {
        let n = self.config.ui.scroll_lines;
        match &mut self.mode {
            Mode::View(state) => {
                let max_scroll = state.line_count().saturating_sub(1);
                state.scroll = (state.scroll + n).min(max_scroll);
            }
            Mode::Diff(state) => {
                state.scroll = (state.scroll + n).min(state.max_scroll());
            }
            Mode::Pick(state) => {
                let max = state.filtered_indices.len().saturating_sub(1);
                state.selected = (state.selected + n).min(max);
            }
        }
        if matches!(&self.mode, Mode::Pick(_)) {
            self.prefetch_if_near_end();
            self.update_pick_diff();
        }
    }

    fn scroll_up(&mut self) {
        let n = self.config.ui.scroll_lines;
        match &mut self.mode {
            Mode::View(state) => {
                state.scroll = state.scroll.saturating_sub(n);
            }
            Mode::Diff(state) => {
                state.scroll = state.scroll.saturating_sub(n);
            }
            Mode::Pick(state) => {
                state.selected = state.selected.saturating_sub(n);
            }
        }
        if matches!(&self.mode, Mode::Pick(_)) {
            self.update_pick_diff();
        }
    }

    fn toggle_gitignore(&mut self) {
        if let Mode::View(state) = &mut self.mode {
            let prev_path = state.selected_entry().map(|e| e.path.clone());
            state.show_ignored = !state.show_ignored;
            let commit = state.commit.clone();
            let full_tree = self
                .tree_cache
                .get_or_compute(&self.repo, &commit)
                .cloned()
                .unwrap_or_default();
            if state.show_ignored {
                state.tree = full_tree;
            } else {
                let repo = self.repo.repository();
                state.tree = full_tree
                    .into_iter()
                    .filter(|e| !repo.is_path_ignored(&e.path).unwrap_or(false))
                    .collect();
            }
            state.rebuild_visible();
            let restored = prev_path.map(|p| state.select_path(&p)).unwrap_or(false);
            if !restored {
                state.selected_file = 0;
            }
            state.file_content = crate::mode::FileContent::NotLoaded;
            self.load_view_file();
        }
    }

    fn pick_page_down(&mut self) {
        if let Mode::Pick(state) = &mut self.mode {
            let max = state.filtered_indices.len().saturating_sub(1);
            state.selected = (state.selected + 20).min(max);
        }
        if matches!(&self.mode, Mode::Pick(_)) {
            self.prefetch_if_near_end();
            self.update_pick_diff();
        }
    }

    fn pick_page_up(&mut self) {
        if let Mode::Pick(state) = &mut self.mode {
            state.selected = state.selected.saturating_sub(20);
        }
        if matches!(&self.mode, Mode::Pick(_)) {
            self.update_pick_diff();
        }
    }

    fn in_history(&self) -> bool {
        matches!(&self.mode, Mode::Diff(s) if s.history.is_some())
    }

    /// `H` in Diff: list the commits that changed the selected file and
    /// show the current commit's change to it (or the newest one when the
    /// current commit isn't in that history).
    fn open_history(&mut self) {
        let Mode::Diff(state) = &self.mode else {
            return;
        };
        if state.history.is_some() {
            return;
        }
        let Some(path) = state.selected_path().map(str::to_string) else {
            return;
        };
        let entries = match crate::git::history::file_history(&self.repo, &path, state.to.id) {
            Ok(entries) if !entries.is_empty() => entries,
            Ok(_) => {
                self.set_notice(format!("no history for {path}"));
                return;
            }
            Err(e) => {
                self.set_notice(format!("history failed: {e}"));
                return;
            }
        };
        let selected = entries
            .iter()
            .position(|e| e.commit.id == state.to.id)
            .unwrap_or(0);
        // Same commit and same base: the file diff equals what is on
        // screen, so keep the reading position.
        let entry = &entries[selected];
        let same_view = entry.commit.id == state.to.id
            && entry.parent.as_ref().map(|p| p.id) == Some(state.from.id);
        let scroll = if same_view { state.scroll } else { 0 };
        let history = Box::new(FileHistory {
            path,
            entries,
            selected,
            origin: state.clone(),
        });
        match self.history_diff_state(history) {
            Ok(mut next) => {
                next.scroll = scroll.min(next.max_scroll());
                self.history_list_offset = 0;
                self.selection = None;
                self.mode = Mode::Diff(next);
            }
            Err(_) => self.set_notice("history failed: could not diff the file".into()),
        }
    }

    /// The Diff state showing `hist.selected`'s change to the file, always
    /// unified so it fits the right half. Hands `hist` back on failure.
    fn history_diff_state(&self, hist: Box<FileHistory>) -> Result<DiffState, Box<FileHistory>> {
        let entry = &hist.entries[hist.selected];
        let diff = crate::git::diff::compute_file_diff(
            &self.repo,
            entry.parent.as_ref().map(|p| p.id),
            entry.commit.id,
            &hist.path,
        );
        let Ok(diff) = diff else {
            return Err(hist);
        };
        // A root commit diffs against the empty tree; `from` only keys
        // caches there, and the added file has no old side to load.
        let from = entry.parent.clone().unwrap_or_else(|| entry.commit.clone());
        let mut state = DiffState::new(from, entry.commit.clone(), diff);
        state.side_by_side = false;
        state.prev_view_file = hist.origin.prev_view_file;
        state.history = Some(hist);
        Ok(state)
    }

    /// Move the History selection one commit older (`down`) or newer.
    /// Move the History selection one commit older (`down`) or newer. Only
    /// the cursor moves now; the diff follows once navigation settles, so
    /// holding j/k doesn't diff and highlight every commit passed over.
    fn history_move(&mut self, down: bool) {
        let Mode::Diff(state) = &mut self.mode else {
            return;
        };
        let Some(hist) = &mut state.history else {
            return;
        };
        let idx = if down {
            (hist.selected + 1).min(hist.entries.len().saturating_sub(1))
        } else {
            hist.selected.saturating_sub(1)
        };
        if idx != hist.selected {
            hist.selected = idx;
            self.pending_history_load = Some(Instant::now());
        }
    }

    /// Click in the History list: select and load at once.
    fn history_select(&mut self, idx: usize) {
        let Mode::Diff(state) = &mut self.mode else {
            return;
        };
        let Some(hist) = &mut state.history else {
            return;
        };
        if idx >= hist.entries.len() {
            return;
        }
        hist.selected = idx;
        self.load_history_entry();
    }

    /// Called from the main loop: load the selected History entry's diff
    /// once j/k navigation has settled.
    pub fn tick_pending_history_load(&mut self) {
        let Some(requested) = self.pending_history_load else {
            return;
        };
        if requested.elapsed() >= VIEW_LOAD_DEBOUNCE {
            self.load_history_entry();
        }
    }

    /// Whether a debounced load is waiting, so the loop wakes up for it.
    pub fn has_pending_load(&self) -> bool {
        self.pending_view_load.is_some() || self.pending_history_load.is_some()
    }

    /// Show the selected History entry's diff unless it is already shown.
    /// On failure the cursor returns to the entry still on screen.
    fn load_history_entry(&mut self) {
        self.pending_history_load = None;
        let Mode::Diff(state) = &mut self.mode else {
            return;
        };
        let shown = state.to.id;
        let Some(hist) = state.history.take() else {
            return;
        };
        if hist.entries[hist.selected].commit.id == shown {
            state.history = Some(hist);
            return;
        }
        match self.history_diff_state(hist) {
            Ok(next) => {
                self.selection = None;
                self.mode = Mode::Diff(next);
            }
            Err(mut hist) => {
                if let Some(pos) = hist.entries.iter().position(|e| e.commit.id == shown) {
                    hist.selected = pos;
                }
                if let Mode::Diff(state) = &mut self.mode {
                    state.history = Some(hist);
                }
                self.set_notice("could not diff this commit".into());
            }
        }
    }

    /// `L` in History: the selected history commit's full commit diff
    /// (against its first parent, like Pick `Tab`), with the history file
    /// selected. Keeps the origin's layout; unified keeps the reading
    /// position since the file's lines are the same there.
    fn history_to_commit_diff(&mut self) {
        let Mode::Diff(state) = &self.mode else {
            return;
        };
        let Some(hist) = &state.history else {
            return;
        };
        let entry = &hist.entries[hist.selected];
        let commit = entry.commit.clone();
        let parent = entry.parent.clone();
        let path = hist.path.clone();
        let side_by_side = hist.origin.side_by_side;
        let prev_view_file = hist.origin.prev_view_file;
        // The scroll belongs to the diff on screen, which lags the cursor
        // while a debounced load is pending.
        let scroll = if side_by_side || state.to.id != commit.id {
            0
        } else {
            state.scroll
        };

        let diff = match &parent {
            Some(p) => self
                .diff_cache
                .get_or_compute(&self.repo, p, &commit)
                .cloned(),
            None => crate::git::diff::compute_root_diff(&self.repo, commit.id),
        };
        let Ok(diff) = diff else {
            self.set_notice("could not diff this commit".into());
            return;
        };
        self.pending_history_load = None;
        // A root commit diffs against the empty tree; `from` only keys
        // caches there (see `history_diff_state`).
        let from = parent.unwrap_or_else(|| commit.clone());
        let mut next = DiffState::new(from, commit, diff);
        next.side_by_side = side_by_side;
        next.prev_view_file = prev_view_file;
        if let Some(pos) = next.diff_result.files.iter().position(|f| {
            f.change
                .as_ref()
                .is_some_and(|c| c.new_path() == Some(&path) || c.old_path() == Some(&path))
        }) {
            next.selected_file = pos;
            next.scroll = scroll.min(next.max_scroll());
        }
        self.selection = None;
        self.mode = Mode::Diff(next);
    }

    /// `Esc` in History: back to the commit diff it was opened from.
    fn close_history(&mut self) {
        if let Mode::Diff(state) = &mut self.mode {
            if let Some(hist) = state.history.take() {
                self.pending_history_load = None;
                self.selection = None;
                self.mode = Mode::Diff(hist.origin);
            }
        }
    }

    fn toggle_view(&mut self) {
        if let Mode::Diff(state) = &mut self.mode {
            state.side_by_side = !state.side_by_side;
        }
    }

    /// Flip soft-wrap for the View/Diff content panes and persist it like
    /// the theme choice. Scroll offsets are in logical lines, so they stay
    /// valid across the toggle.
    fn toggle_wrap(&mut self) {
        if !matches!(self.mode, Mode::View(_) | Mode::Diff(_)) {
            return;
        }
        self.config.ui.word_wrap = !self.config.ui.word_wrap;
        if !cfg!(test) {
            let _ = self.config.save();
        }
    }

    fn make_view_state(&mut self, commit: CommitInfo) -> ViewState {
        let tree = self
            .tree_cache
            .get_or_compute(&self.repo, &commit)
            .cloned()
            .unwrap_or_default();
        let changed_stats = {
            let repository = self.repo.repository();
            if let Ok(commit_obj) = repository.find_commit(commit.id) {
                if let Ok(parent) = commit_obj.parent(0) {
                    let parent_info = CommitInfo::from_git_commit(&parent);
                    self.diff_cache
                        .get_or_compute(&self.repo, &parent_info, &commit)
                        .map(|r| {
                            r.files
                                .iter()
                                .filter_map(|f| {
                                    let path = f.change.as_ref().map(|c| c.path().to_string())?;
                                    let added = f
                                        .lines
                                        .iter()
                                        .filter(|l| {
                                            matches!(l, crate::git::diff::DiffLine::Added { .. })
                                        })
                                        .count();
                                    let removed = f
                                        .lines
                                        .iter()
                                        .filter(|l| {
                                            matches!(l, crate::git::diff::DiffLine::Removed { .. })
                                        })
                                        .count();
                                    Some((path, (added, removed)))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    HashMap::new()
                }
            } else {
                HashMap::new()
            }
        };
        let changed_paths = changed_stats.keys().cloned().collect();
        let visible = (0..tree.len()).collect();
        ViewState {
            commit,
            tree,
            collapsed: std::collections::HashSet::new(),
            visible,
            selected_file: 0,
            file_content: crate::mode::FileContent::NotLoaded,
            scroll: 0,
            show_ignored: true,
            changed_paths,
            changed_stats,
        }
    }

    fn update_pick_diff(&mut self) {
        let (parent_info, commit) = {
            let Mode::Pick(state) = &mut self.mode else {
                return;
            };
            state.selected_diff = None;
            state.selected_diff_file = 0;
            let Some(&idx) = state.filtered_indices.get(state.selected) else {
                return;
            };
            let commit = state.commits[idx].clone();
            let repository = self.repo.repository();
            let Ok(commit_obj) = repository.find_commit(commit.id) else {
                return;
            };
            let parent = match commit_obj.parent(0) {
                Ok(p) => p,
                Err(_) => return,
            };
            (CommitInfo::from_git_commit(&parent), commit)
        };
        let diff = self
            .diff_cache
            .get_or_compute(&self.repo, &parent_info, &commit)
            .ok()
            .cloned();
        if let Mode::Pick(state) = &mut self.mode {
            state.selected_diff = diff;
        }
    }

    /// Schedule loading the selected file after VIEW_LOAD_DEBOUNCE of
    /// navigation quiet. Cached content and non-file selections apply
    /// immediately.
    fn request_view_file_load(&mut self) {
        let key = {
            let Mode::View(state) = &mut self.mode else {
                return;
            };
            state.scroll = 0;
            state
                .selected_entry()
                .filter(|e| matches!(e.kind, EntryKind::File))
                .map(|e| (state.commit.id, e.path.clone()))
        };
        let Some(key) = key else {
            if let Mode::View(vs) = &mut self.mode {
                vs.file_content = crate::mode::FileContent::NotLoaded;
            }
            self.pending_view_load = None;
            return;
        };
        if let Some(content) = self.content_cache.get(&key) {
            if let Mode::View(vs) = &mut self.mode {
                vs.file_content = content;
            }
            self.pending_view_load = None;
            return;
        }
        if let Mode::View(vs) = &mut self.mode {
            vs.file_content = crate::mode::FileContent::Loading;
        }
        self.pending_view_load = Some(Instant::now());
    }

    /// Called from the main loop: run the debounced load once navigation
    /// has settled.
    pub fn tick_pending_view_load(&mut self) {
        let Some(requested) = self.pending_view_load else {
            return;
        };
        if requested.elapsed() >= VIEW_LOAD_DEBOUNCE {
            self.load_view_file();
        }
    }

    fn load_view_file(&mut self) {
        self.pending_view_load = None;
        let to_load = match &self.mode {
            Mode::View(state) => state
                .selected_entry()
                .filter(|e| matches!(e.kind, EntryKind::File))
                .map(|e| (e.path.clone(), state.commit.clone())),
            _ => None,
        };

        if let Mode::View(vs) = &mut self.mode {
            vs.scroll = 0;
        }

        let Some((path, commit)) = to_load else {
            if let Mode::View(vs) = &mut self.mode {
                vs.file_content = crate::mode::FileContent::NotLoaded;
            }
            return;
        };

        let content = self
            .load_file_content(&commit, &path)
            .unwrap_or(crate::mode::FileContent::NotLoaded);
        if let Mode::View(vs) = &mut self.mode {
            vs.file_content = content;
        }
    }

    /// Read and highlight `path` at `commit`, through `content_cache`
    /// (shared by View and Diff). None when the blob can't be read.
    fn load_file_content(
        &mut self,
        commit: &CommitInfo,
        path: &str,
    ) -> Option<crate::mode::FileContent> {
        let key = (commit.id, path.to_string());
        if let Some(content) = self.content_cache.get(&key) {
            return Some(content);
        }
        let content = if is_binary_blob(&self.repo, commit, path).unwrap_or(false) {
            crate::mode::FileContent::Binary
        } else {
            let raw = read_blob(&self.repo, commit, path).ok()?;
            let highlighted = if raw.len() <= MAX_HIGHLIGHT_BYTES {
                self.highlight.highlight(&raw, path)
            } else {
                HighlightEngine::plain_lines(&raw)
            };
            crate::mode::FileContent::Text { raw, highlighted }
        };
        self.content_cache.insert(key, content.clone());
        Some(content)
    }

    /// Whether the Diff view renders with Advanced diff color: the setting
    /// is on and the palette can tint backgrounds.
    pub fn advanced_diff(&self) -> bool {
        self.config.ui.advanced_diff && self.palette.diff_bg(true, false).is_some()
    }

    /// Fill `diff_highlight` with the selected diff file's old/new blob
    /// highlights. Called on every Diff render; a no-op while the
    /// (from, to, file) key is unchanged or Advanced diff color is off.
    pub fn ensure_diff_highlight(&mut self) {
        if !self.advanced_diff() {
            return;
        }
        let Mode::Diff(state) = &self.mode else {
            return;
        };
        let key = (state.from.id, state.to.id, state.selected_file);
        if self.diff_highlight.as_ref().is_some_and(|h| h.key == key) {
            return;
        }
        let change = state
            .diff_result
            .files
            .get(state.selected_file)
            .and_then(|f| f.change.clone());
        let (from, to) = (state.from.clone(), state.to.clone());
        let lines = |content: Option<crate::mode::FileContent>| match content {
            Some(crate::mode::FileContent::Text { highlighted, .. }) => Some(highlighted),
            _ => None,
        };
        let old = change
            .as_ref()
            .and_then(|c| c.old_path())
            .and_then(|p| lines(self.load_file_content(&from, p)));
        let new = change
            .as_ref()
            .and_then(|c| c.new_path())
            .and_then(|p| lines(self.load_file_content(&to, p)));
        self.diff_highlight = Some(crate::mode::DiffHighlight { key, old, new });
    }

    fn toggle_diff_color(&mut self) {
        if !matches!(self.mode, Mode::Diff(_)) {
            return;
        }
        self.config.ui.advanced_diff = !self.config.ui.advanced_diff;
        if !cfg!(test) {
            let _ = self.config.save();
        }
    }

    fn force_rebuild_index(&mut self) {
        if self.index_rx.is_some() {
            if !self.search_modal.is_open() {
                self.search_modal.set_loading("Indexing...");
            }
            return;
        }
        self.engine_error = None;
        self.engine_rx = None;
        self.search_tx = None;
        self.search_rx = None;
        self.search_pending = false;
        self.search_engine = None;
        let repo_workdir = self
            .repo
            .repository()
            .workdir()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();
        self.search_modal.set_loading("Starting indexer...");

        let (tx, rx) = mpsc::channel::<IndexMessage>();
        self.index_rx = Some(rx);

        std::thread::spawn(move || {
            let opts = crate::search::indexer::IndexOptions {
                force: true,
                ..Default::default()
            };
            let repo = match crate::git::repo::GitRepo::open(&repo_workdir) {
                Ok(r) => r,
                Err(e) => {
                    let _ = tx.send(IndexMessage::Done(Err(e.to_string())));
                    return;
                }
            };
            let progress_tx = tx.clone();
            let result = crate::search::silence::with_silenced_stdio(|| {
                crate::search::indexer::build_index(&repo, &repo_workdir, &opts, |msg| {
                    let _ = progress_tx.send(IndexMessage::Progress(msg.to_string()));
                })
            });
            let _ = tx.send(IndexMessage::Done(result.map_err(|e| e.to_string())));
        });
    }

    /// Compare current HEAD against the last snapshot. Updates the snapshot
    /// on change. Unreadable HEAD (unborn, deleted .git) is treated as no
    /// change so the app keeps running and retries next tick.
    pub fn check_repo_changed(&mut self) -> bool {
        let current = self.repo.head_info();
        if current.is_none() {
            return false;
        }
        if current != self.last_head {
            self.last_head = current;
            true
        } else {
            false
        }
    }

    /// Rebuild the commit store from the current HEAD and, in Pick mode,
    /// re-apply the active filter and restore the selection by commit oid.
    /// Outside Pick mode only the store is rebuilt; callers refresh the
    /// visible state when transitioning back to Pick. Returns `true` if the
    /// store was rebuilt, `false` if the rebuild failed (e.g. concurrent
    /// gc/lock) and the caller should decide how to retry.
    pub fn apply_repo_refresh(&mut self) -> bool {
        let prev_total = self.store.total_loaded();
        let mut new_store = match CommitStore::new(&self.repo, 200) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("repo refresh failed to rebuild commit store: {}", e);
                return false;
            }
        };
        // Keep the previous scroll depth available after the rebuild.
        while new_store.total_loaded() < prev_total && !new_store.exhausted {
            if new_store.load_batch(&self.repo).is_err() {
                break;
            }
        }
        self.store = new_store;
        self.repo_changed = false;

        if let Mode::Pick(state) = &mut self.mode {
            let prev_oid = state
                .filtered_indices
                .get(state.selected)
                .map(|&i| state.commits[i].id);
            let prev_selected = state.selected;
            state.commits = self.store.loaded.clone();
            let query = state.query().map(|s| s.to_string());
            match query {
                Some(q) => state.update_filter(&q),
                None => {
                    state.filtered_indices = (0..state.commits.len()).collect();
                    state.scroll = 0;
                }
            }
            state.selected = prev_oid
                .and_then(|oid| state.commits.iter().position(|c| c.id == oid))
                .and_then(|full_idx| state.filtered_indices.iter().position(|&i| i == full_idx))
                .unwrap_or_else(|| {
                    prev_selected.min(state.filtered_indices.len().saturating_sub(1))
                });
        }
        if matches!(self.mode, Mode::Pick(_)) {
            self.update_pick_diff();
        }
        true
    }

    /// Called every main-loop iteration. Checks HEAD at most once per
    /// HEAD_POLL_INTERVAL. In Pick mode a detected change refreshes the
    /// commit list immediately; in View/Diff it only raises `repo_changed`
    /// so the footer can show a notice without disturbing the viewed content.
    pub fn poll_repo_watch(&mut self) {
        if self.last_head_check.elapsed() < HEAD_POLL_INTERVAL {
            return;
        }
        self.last_head_check = Instant::now();
        let prev_head = self.last_head.clone();
        if self.check_repo_changed() {
            if matches!(self.mode, Mode::Pick(_)) {
                if !self.apply_repo_refresh() {
                    // Store rebuild failed: restore the snapshot so the
                    // next tick detects the change again and retries.
                    self.last_head = prev_head;
                }
            } else {
                self.repo_changed = true;
            }
        }
    }

    pub fn is_indexing(&self) -> bool {
        self.index_rx.is_some() || self.engine_rx.is_some() || self.search_pending
    }

    pub fn drain_index_messages(&mut self) {
        let Some(rx) = self.index_rx.as_ref() else {
            return;
        };
        let mut done = false;
        let mut failure: Option<String> = None;
        loop {
            match rx.try_recv() {
                Ok(IndexMessage::Progress(msg)) => self.search_modal.set_loading(msg),
                Ok(IndexMessage::Done(Ok(()))) => {
                    done = true;
                    break;
                }
                Ok(IndexMessage::Done(Err(e))) => {
                    done = true;
                    failure = Some(e);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            self.index_rx = None;
            self.search_engine = None;
            if let Some(e) = failure {
                self.search_modal
                    .set_loading(format!("Index build failed: {} (Esc)", e));
            } else {
                self.start_loading_engine();
            }
            self.needs_clear = true;
        }
    }

    pub fn drain_engine_messages(&mut self) {
        let Some(rx) = self.engine_rx.as_ref() else {
            return;
        };
        let mut done = false;
        let mut failure: Option<String> = None;
        let modal_was_open = self.search_modal.is_open();
        loop {
            match rx.try_recv() {
                Ok(EngineMessage::Progress(msg)) => {
                    if modal_was_open {
                        self.search_modal.set_loading(msg);
                    }
                }
                Ok(EngineMessage::Ready(engine)) => {
                    self.search_engine = Some(*engine);
                    done = true;
                    break;
                }
                Ok(EngineMessage::Failed(msg)) => {
                    done = true;
                    failure = Some(msg);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    done = true;
                    break;
                }
            }
        }
        if done {
            self.engine_rx = None;
            self.needs_clear = true;
            if let Some(e) = failure {
                self.engine_error = Some(e.clone());
                if modal_was_open {
                    self.search_modal.set_loading(format!(
                        "Search engine failed: {} (Esc to close, I to rebuild)",
                        e
                    ));
                }
            } else if self.search_engine.is_some() {
                if let Some(engine) = self.search_engine.take() {
                    self.spawn_search_worker(engine);
                }
                self.engine_error = None;
                if modal_was_open {
                    self.search_modal.open();
                    if !self.search_modal.state.input().is_empty() {
                        self.run_semantic_search();
                    }
                }
            } else if modal_was_open {
                self.search_modal.close();
            }
        }
    }

    fn try_preload_engine(&mut self) {
        let index_dir = self.index_dir();
        if crate::search::indexer::index_status(&index_dir)
            != crate::search::indexer::IndexStatus::Ready
        {
            return;
        }
        self.start_loading_engine();
    }

    fn index_dir(&self) -> std::path::PathBuf {
        let repo_workdir = self
            .repo
            .repository()
            .workdir()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();
        crate::search::indexer::index_dir_for(&repo_workdir)
    }

    fn start_loading_engine(&mut self) {
        if self.engine_rx.is_some() || self.search_rx.is_some() {
            return;
        }
        let index_dir = self.index_dir();
        if crate::search::indexer::index_status(&index_dir)
            != crate::search::indexer::IndexStatus::Ready
        {
            return;
        }
        let (tx, rx) = mpsc::channel::<EngineMessage>();
        self.engine_rx = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(EngineMessage::Progress(
                "Loading embedding model...".to_string(),
            ));
            let result =
                crate::search::silence::with_silenced_stdio(|| SearchEngine::open(&index_dir));
            let msg = match result {
                Ok(engine) => EngineMessage::Ready(Box::new(engine)),
                Err(e) => EngineMessage::Failed(e.to_string()),
            };
            let _ = tx.send(msg);
        });
    }

    fn spawn_search_worker(&mut self, engine: SearchEngine) {
        self.search_engine = None;
        let (stx, worker_rx) = mpsc::channel::<String>();
        let (worker_tx, srx) = mpsc::channel::<SearchOutcome>();
        self.search_tx = Some(stx);
        self.search_rx = Some(srx);
        let limit = self.config.search.result_limit;
        std::thread::spawn(move || {
            while let Ok(query) = worker_rx.recv() {
                if query.is_empty() {
                    let _ = worker_tx.send(SearchOutcome::default());
                    continue;
                }
                let outcome = engine.search_scored(&query, limit).unwrap_or_default();
                let _ = worker_tx.send(outcome);
            }
        });
    }

    fn open_semantic_search(&mut self) {
        let index_dir = self.index_dir();
        use crate::search::indexer::IndexStatus;
        match crate::search::indexer::index_status(&index_dir) {
            IndexStatus::Missing => {
                self.search_modal
                    .set_loading("No index found. Press I to build, Esc to close.");
                return;
            }
            IndexStatus::SchemaOutdated => {
                self.search_modal
                    .set_loading("Index schema outdated — rebuilding...");
                self.force_rebuild_index();
                return;
            }
            IndexStatus::Ready => {}
        }
        if self.search_rx.is_some() {
            self.search_modal.open();
            if !self.search_modal.state.input().is_empty() {
                self.run_semantic_search();
            }
            return;
        }
        if let Some(ref err) = self.engine_error {
            let msg = format!(
                "Model unavailable: {}. Press I to rebuild index, Esc to close.",
                err
            );
            self.search_modal.set_loading(msg);
            return;
        }
        self.search_modal.set_loading("Loading embedding model...");
        self.start_loading_engine();
    }

    fn run_semantic_search(&mut self) {
        let query = self.search_modal.state.input().to_string();
        if query.is_empty() {
            self.search_modal.set_results(vec![]);
            return;
        }
        if let Some(tx) = &self.search_tx {
            self.search_pending = true;
            let _ = tx.send(query);
        }
    }

    pub fn drain_search_results(&mut self) {
        let Some(rx) = self.search_rx.as_ref() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.search_modal.set_outcome(outcome);
                    self.search_pending = false;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.search_rx = None;
                    self.search_tx = None;
                    self.search_pending = false;
                    break;
                }
            }
        }
    }

    fn lookup_commit(&self, oid: git2::Oid) -> Option<CommitInfo> {
        if let Some(c) = self.store.loaded.iter().find(|c| c.id == oid) {
            return Some(c.clone());
        }
        let repository = self.repo.repository();
        repository
            .find_commit(oid)
            .ok()
            .map(|c| CommitInfo::from_git_commit(&c))
    }

    fn select_search_result(&mut self) {
        use crate::search::DocKind;
        let result = self
            .search_modal
            .results()
            .get(self.search_modal.selected)
            .cloned();
        let Some(result) = result else { return };
        self.search_modal.close();

        let Ok(git_oid) = git2::Oid::from_str(&result.meta.commit_oid) else {
            return;
        };
        let Some(commit) = self.lookup_commit(git_oid) else {
            return;
        };

        match result.meta.kind {
            DocKind::Commit => {
                let parent_info = {
                    let repository = self.repo.repository();
                    repository
                        .find_commit(commit.id)
                        .ok()
                        .and_then(|c| c.parent(0).ok())
                        .map(|p| CommitInfo::from_git_commit(&p))
                };
                if let Some(parent) = parent_info {
                    if let Ok(diff_result) = self
                        .diff_cache
                        .get_or_compute(&self.repo, &parent, &commit)
                        .cloned()
                    {
                        self.mode = Mode::Diff(DiffState::new(parent, commit, diff_result));
                    }
                } else {
                    let view_state = self.make_view_state(commit);
                    self.mode = Mode::View(view_state);
                    self.load_view_file();
                }
            }
            DocKind::File | DocKind::Symbol => {
                let path = result.meta.path.clone().unwrap_or_default();
                let line = result.meta.line_start;
                let mut view_state = self.make_view_state(commit);
                view_state.select_path(&path);
                if let Some(line_start) = line {
                    view_state.scroll = line_start as usize;
                }
                self.mode = Mode::View(view_state);
                self.load_view_file();
            }
        }
    }

    fn next_theme(&mut self) {
        let names: Vec<&str> = crate::theme::THEMES.iter().map(|(n, _)| *n).collect();
        let current_idx = names
            .iter()
            .position(|&n| n == self.theme_name)
            .unwrap_or(0);
        let next_idx = (current_idx + 1) % names.len();
        self.theme_name = names[next_idx].to_string();
        self.palette = crate::theme::resolve_palette(Some(&self.theme_name));
        self.highlight.set_theme(self.palette.to_highlight_map());
        // Cached highlights carry the old palette.
        self.content_cache.clear();
        self.diff_highlight = None;
        if let Mode::View(s) = &self.mode {
            let prev_scroll = s.scroll;
            self.load_view_file();
            if let Mode::View(s) = &mut self.mode {
                s.scroll = prev_scroll.min(s.line_count().saturating_sub(1));
            }
        }
        self.config.theme.name = self.theme_name.clone();
        if !cfg!(test) {
            let _ = self.config.save();
        }
    }
}

fn rect_contains(rect: Option<Rect>, col: u16, row: u16) -> bool {
    rect.is_some_and(|r| r.contains(Position::new(col, row)))
}

/// Map a click inside a bordered List widget to an item index, using the
/// scroll offset captured at render time. None when the click is outside
/// the list's inner area.
fn list_row_index(rect: Option<Rect>, offset: usize, col: u16, row: u16) -> Option<usize> {
    let inner = rect?.inner(Margin::new(1, 1));
    if !inner.contains(Position::new(col, row)) {
        return None;
    }
    Some(offset + (row - inner.y) as usize)
}

fn restore_file_selection(state: &mut ViewState, prev_path: Option<String>) {
    let Some(path) = prev_path else {
        return;
    };
    if state.select_path(&path) {
        return;
    }
    // Path gone in this commit: fall back to the nearest existing ancestor.
    let mut parent = path.as_str();
    while let Some(pos) = parent.rfind('/') {
        parent = &path[..pos];
        if state.select_path(parent) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::repo::tests::{add_file_commit, init_test_repo, init_test_repo_with_n_commits};

    fn test_app() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First commit");
        add_file_commit(&repo, "b.txt", b"second", "Second commit");
        add_file_commit(&repo, "a.txt", b"third", "Third commit");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let app = App::new(git_repo, Config::default()).unwrap();
        (dir, app)
    }

    fn test_app_with_repo() -> (tempfile::TempDir, git2::Repository, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First commit");
        add_file_commit(&repo, "b.txt", b"second", "Second commit");
        add_file_commit(&repo, "a.txt", b"third", "Third commit");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let app = App::new(git_repo, Config::default()).unwrap();
        (dir, repo, app)
    }

    #[test]
    fn test_check_repo_changed_noop_without_changes() {
        let (_dir, _repo, mut app) = test_app_with_repo();
        assert!(!app.check_repo_changed());
    }

    #[test]
    fn test_check_repo_changed_detects_external_commit() {
        let (_dir, repo, mut app) = test_app_with_repo();
        add_file_commit(&repo, "c.txt", b"new", "External commit");
        assert!(app.check_repo_changed());
        // Snapshot updated: second call is a no-op
        assert!(!app.check_repo_changed());
    }

    #[test]
    fn test_apply_repo_refresh_shows_new_commit_and_preserves_selection() {
        let (_dir, repo, mut app) = test_app_with_repo();
        // Select "Second commit" (index 1)
        app.handle_key(KeyCode::Char('j'));
        let selected_oid = {
            let Mode::Pick(state) = &app.mode else {
                panic!("expected pick mode")
            };
            state.commits[state.filtered_indices[state.selected]].id
        };

        add_file_commit(&repo, "c.txt", b"new", "External commit");
        assert!(app.check_repo_changed());
        app.apply_repo_refresh();

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 4);
        // Same commit still selected, shifted down by the new commit
        assert_eq!(
            state.commits[state.filtered_indices[state.selected]].id,
            selected_oid
        );
        assert_eq!(state.selected, 2);
        assert!(!app.repo_changed);
    }

    #[test]
    fn test_apply_repo_refresh_clamps_selection_after_history_rewrite() {
        let (_dir, repo, mut app) = test_app_with_repo();
        // Selection stays on newest commit (index 0)
        let first_commit_oid = {
            let Mode::Pick(state) = &app.mode else {
                panic!("expected pick mode")
            };
            state.commits[2].id
        };
        // Hard-reset to the oldest commit: the selected (newest) oid disappears
        let obj = repo.find_object(first_commit_oid, None).unwrap();
        repo.reset(&obj, git2::ResetType::Hard, None).unwrap();

        assert!(app.check_repo_changed());
        app.apply_repo_refresh();

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 1);
        assert_eq!(state.selected, 0);
    }

    #[test]
    fn test_apply_repo_refresh_keeps_active_filter() {
        let (_dir, repo, mut app) = test_app_with_repo();
        // Filter to "second" → 1 match
        app.handle_key(KeyCode::Char('/'));
        for c in "second".chars() {
            app.handle_key(KeyCode::Char(c));
        }
        app.handle_key(KeyCode::Enter);

        add_file_commit(&repo, "d.txt", b"x", "Second helping");
        assert!(app.check_repo_changed());
        app.apply_repo_refresh();

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        // Filter still applied and re-run over the new list: both "Second*" match
        assert_eq!(state.filtered_indices.len(), 2);
        assert_eq!(state.commits.len(), 4);
    }

    #[test]
    fn test_back_applies_pending_refresh() {
        let (_dir, repo, mut app) = test_app_with_repo();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));

        add_file_commit(&repo, "c.txt", b"new", "External commit");
        assert!(app.check_repo_changed());
        app.repo_changed = true; // as poll_repo_watch sets it outside Pick

        app.handle_key(KeyCode::Esc);
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 4);
        assert!(!app.repo_changed);
    }

    #[test]
    fn test_poll_repo_watch_refreshes_immediately_in_pick() {
        let (_dir, repo, mut app) = test_app_with_repo();
        add_file_commit(&repo, "c.txt", b"new", "External commit");
        app.last_head_check = std::time::Instant::now() - HEAD_POLL_INTERVAL;

        app.poll_repo_watch();

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 4);
        assert!(!app.repo_changed);
    }

    #[test]
    fn test_poll_repo_watch_defers_refresh_outside_pick() {
        let (_dir, repo, mut app) = test_app_with_repo();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));

        add_file_commit(&repo, "c.txt", b"new", "External commit");
        app.last_head_check = std::time::Instant::now() - HEAD_POLL_INTERVAL;

        app.poll_repo_watch();

        // Viewed content untouched; only the flag is raised
        assert!(app.repo_changed);
        assert!(matches!(app.mode, Mode::View(_)));
    }

    #[test]
    fn test_poll_repo_watch_respects_interval() {
        let (_dir, repo, mut app) = test_app_with_repo();
        add_file_commit(&repo, "c.txt", b"new", "External commit");
        // last_head_check was just set in App::new → within the interval
        app.poll_repo_watch();

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 3);
        assert!(!app.repo_changed);
    }

    #[test]
    fn test_poll_repo_watch_retries_after_failed_refresh() {
        let (dir, repo, mut app) = test_app_with_repo();
        add_file_commit(&repo, "c.txt", b"new", "External commit");
        // Corrupt the object store so CommitStore::new fails while HEAD
        // refs remain readable.
        let objects = dir.path().join(".git").join("objects");
        let backup = dir.path().join("objects-backup");
        std::fs::rename(&objects, &backup).unwrap();

        app.last_head_check = std::time::Instant::now() - HEAD_POLL_INTERVAL;
        app.poll_repo_watch();
        // Refresh failed: list unchanged, snapshot rolled back for retry.
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 3);

        std::fs::rename(&backup, &objects).unwrap();
        app.last_head_check = std::time::Instant::now() - HEAD_POLL_INTERVAL;
        app.poll_repo_watch();
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert_eq!(state.commits.len(), 4);
    }

    #[test]
    fn test_app_starts_in_pick_mode() {
        let (_dir, app) = test_app();
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_pick_to_view() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
    }

    #[test]
    fn test_view_to_pick() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        app.handle_key(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_view_to_diff_to_pick() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        app.handle_key(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_quit() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('q'));
        assert!(app.should_quit);
    }

    #[test]
    fn test_move_selection() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('j'));
        if let Mode::Pick(state) = &app.mode {
            assert_eq!(state.selected, 1);
        }
        app.handle_key(KeyCode::Char('k'));
        if let Mode::Pick(state) = &app.mode {
            assert_eq!(state.selected, 0);
        }
    }

    #[test]
    fn test_search_mode() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('/'));
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert!(matches!(
            state.search,
            crate::mode::SearchState::Active { .. }
        ));
        app.handle_key(KeyCode::Char('t'));
        app.handle_key(KeyCode::Char('h'));
        app.handle_key(KeyCode::Enter);
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick mode")
        };
        assert!(matches!(
            state.search,
            crate::mode::SearchState::Idle { .. }
        ));
    }

    #[test]
    fn test_view_loads_syntax_highlighted_content() {
        let (dir, repo) = init_test_repo();
        add_file_commit(
            &repo,
            "main.rs",
            b"fn main() {\n    println!(\"hi\");\n}\n",
            "Add rust file",
        );

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let Mode::View(state) = &app.mode else {
            panic!("expected view mode");
        };
        let crate::mode::FileContent::Text { raw, highlighted } = &state.file_content else {
            panic!("expected text content");
        };
        assert!(raw.contains("fn main"));
        assert!(!highlighted.is_empty());
        assert!(highlighted
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.style.fg.is_some()));
    }

    #[test]
    fn test_view_highlights_markdown() {
        let (dir, repo) = init_test_repo();
        add_file_commit(
            &repo,
            "readme.md",
            b"# Title\nSome **bold** text.\n",
            "Add markdown",
        );

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let Mode::View(state) = &app.mode else {
            panic!("expected view mode");
        };
        let crate::mode::FileContent::Text { highlighted, .. } = &state.file_content else {
            panic!("expected text content");
        };
        assert!(!highlighted.is_empty());
        assert!(highlighted
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.style.fg.is_some()));
    }

    // ── Navigation boundary tests ──

    #[test]
    fn test_move_up_at_top_does_not_underflow() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('k'));
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(state.selected, 0);
    }

    #[test]
    fn test_move_down_at_bottom_does_not_overflow() {
        let (_dir, mut app) = test_app();
        let max_idx = {
            let Mode::Pick(state) = &app.mode else {
                panic!("expected pick")
            };
            state.filtered_indices.len() - 1
        };
        for _ in 0..max_idx + 5 {
            app.handle_key(KeyCode::Char('j'));
        }
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(state.selected, max_idx);
    }

    #[test]
    fn test_view_mode_file_navigation_bounds() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"a", "A");
        add_file_commit(&repo, "b.txt", b"b", "B");
        add_file_commit(&repo, "c.txt", b"c", "C");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let file_count = {
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            s.tree.len()
        };
        assert!(file_count > 0);

        for _ in 0..file_count + 5 {
            app.handle_key(KeyCode::Char('j'));
        }
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(s.selected_file < file_count);

        for _ in 0..file_count + 5 {
            app.handle_key(KeyCode::Char('k'));
        }
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_file, 0);
    }

    // ── Ctrl key handler tests ──

    #[test]
    fn test_ctrl_c_quits() {
        let (_dir, mut app) = test_app();
        assert!(!app.should_quit);
        app.handle_ctrl_key(KeyCode::Char('c'));
        assert!(app.should_quit);
    }

    #[test]
    fn test_ctrl_d_toggles_debug() {
        let (_dir, mut app) = test_app();
        assert!(!app.debug_overlay);
        app.handle_ctrl_key(KeyCode::Char('d'));
        assert!(app.debug_overlay);
        app.handle_ctrl_key(KeyCode::Char('d'));
        assert!(!app.debug_overlay);
    }

    #[test]
    fn test_ctrl_p_next_commit_in_view() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        app.handle_ctrl_key(KeyCode::Char('n'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let older_id = s.commit.id;
        let _ = s;

        app.handle_ctrl_key(KeyCode::Char('p'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_ne!(s.commit.id, older_id, "should have moved to newer commit");
    }

    #[test]
    fn test_ctrl_n_prev_commit_in_view() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let first_id = s.commit.id;
        let _ = s;

        app.handle_ctrl_key(KeyCode::Char('n'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_ne!(s.commit.id, first_id, "should have moved to older commit");
    }

    #[test]
    fn test_ctrl_n_at_oldest_stays() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        let last_commit_id = app.store.loaded.last().unwrap().id;

        loop {
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            if s.commit.id == last_commit_id {
                break;
            }
            let _ = s;
            app.handle_ctrl_key(KeyCode::Char('n'));
        }
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let id_before = s.commit.id;
        let _ = s;

        app.handle_ctrl_key(KeyCode::Char('n'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.commit.id, id_before, "should stay at oldest");
    }

    #[test]
    fn test_ctrl_n_in_pick_moves_down() {
        let (_dir, mut app) = test_app();
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0);
        let _ = s;

        app.handle_ctrl_key(KeyCode::Char('n'));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 1);
    }

    #[test]
    fn test_ctrl_p_in_pick_moves_up() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('j'));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 1);
        let _ = s;

        app.handle_ctrl_key(KeyCode::Char('p'));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn test_ctrl_c_closes_search_modal() {
        let (_dir, mut app) = test_app();
        app.search_modal.open();
        assert!(app.search_modal.is_open());
        app.handle_ctrl_key(KeyCode::Char('c'));
        assert!(!app.search_modal.is_open());
        assert!(!app.should_quit);
    }

    #[test]
    fn test_ctrl_n_in_modal_moves_down() {
        use crate::search::modal_state::ModalState;
        use crate::search::{DocKind, DocMeta, SearchResult};
        let (_dir, mut app) = test_app();
        let results: Vec<SearchResult> = (0..5)
            .map(|i| SearchResult {
                score: 0.0,
                meta: DocMeta {
                    doc_id: i,
                    kind: DocKind::File,
                    title: format!("file{}.rs", i),
                    commit_oid: String::new(),
                    path: None,
                    line_start: None,
                    line_end: None,
                },
            })
            .collect();
        app.search_modal.state = ModalState::Results {
            input: "test".into(),
            results,
            weak: false,
        };
        assert_eq!(app.search_modal.selected, 0);
        app.handle_ctrl_key(KeyCode::Char('n'));
        assert_eq!(app.search_modal.selected, 1);
    }

    #[test]
    fn test_search_modal_scroll_up_moves_cursor_not_list() {
        use crate::search::modal_state::ModalState;
        use crate::search::{DocKind, DocMeta, SearchResult};
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (_dir, mut app) = test_app();
        let results: Vec<SearchResult> = (0..40)
            .map(|i| SearchResult {
                score: 0.0,
                meta: DocMeta {
                    doc_id: i,
                    kind: DocKind::File,
                    title: format!("file{}.rs", i),
                    commit_oid: String::new(),
                    path: None,
                    line_start: None,
                    line_end: None,
                },
            })
            .collect();
        app.search_modal.state = ModalState::Results {
            input: "test".into(),
            results,
            weak: false,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        for _ in 0..30 {
            app.handle_ctrl_key(KeyCode::Char('n'));
            terminal.draw(|f| app.render(f)).unwrap();
        }
        let bottom_offset = app.search_modal.list_offset;
        assert!(bottom_offset > 0, "results should have scrolled down");

        app.handle_ctrl_key(KeyCode::Char('p'));
        terminal.draw(|f| app.render(f)).unwrap();
        assert_eq!(app.search_modal.list_offset, bottom_offset);
    }

    #[test]
    fn test_ctrl_p_in_modal_moves_up() {
        use crate::search::modal_state::ModalState;
        use crate::search::{DocKind, DocMeta, SearchResult};
        let (_dir, mut app) = test_app();
        let results: Vec<SearchResult> = (0..5)
            .map(|i| SearchResult {
                score: 0.0,
                meta: DocMeta {
                    doc_id: i,
                    kind: DocKind::File,
                    title: format!("file{}.rs", i),
                    commit_oid: String::new(),
                    path: None,
                    line_start: None,
                    line_end: None,
                },
            })
            .collect();
        app.search_modal.state = ModalState::Results {
            input: "test".into(),
            results,
            weak: false,
        };
        app.search_modal.selected = 2;
        app.handle_ctrl_key(KeyCode::Char('p'));
        assert_eq!(app.search_modal.selected, 1);
    }

    #[test]
    fn test_ctrl_n_in_modal_does_not_move_pick() {
        use crate::search::modal_state::ModalState;
        use crate::search::{DocKind, DocMeta, SearchResult};
        let (_dir, mut app) = test_app();
        let results: Vec<SearchResult> = (0..3)
            .map(|i| SearchResult {
                score: 0.0,
                meta: DocMeta {
                    doc_id: i,
                    kind: DocKind::File,
                    title: format!("file{}.rs", i),
                    commit_oid: String::new(),
                    path: None,
                    line_start: None,
                    line_end: None,
                },
            })
            .collect();
        app.search_modal.state = ModalState::Results {
            input: "test".into(),
            results,
            weak: false,
        };
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0);
        let _ = s;
        app.handle_ctrl_key(KeyCode::Char('n'));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0, "pick mode cursor should not move");
    }

    // ── Search flow tests ──

    #[test]
    fn test_search_full_flow_filter_and_commit() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('/'));
        app.handle_key(KeyCode::Char('t'));
        app.handle_key(KeyCode::Char('h'));
        app.handle_key(KeyCode::Enter);

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick")
        };
        assert!(matches!(
            state.search,
            crate::mode::SearchState::Idle { query: Some(_) }
        ));
    }

    #[test]
    fn test_search_esc_with_empty_commits_query() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('/'));
        app.handle_key(KeyCode::Esc);

        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick")
        };
        assert!(matches!(
            state.search,
            crate::mode::SearchState::Idle { query: None }
        ));
    }

    #[test]
    fn test_search_only_works_in_pick_mode() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        app.handle_key(KeyCode::Char('/'));
        assert!(matches!(app.mode, Mode::View(_)));
    }

    #[test]
    fn test_search_backspace_on_empty() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('/'));
        app.handle_key(KeyCode::Backspace);
        let Mode::Pick(state) = &app.mode else {
            panic!("expected pick")
        };
        match &state.search {
            crate::mode::SearchState::Active { input } => assert!(input.is_empty()),
            _ => panic!("expected active search"),
        }
    }

    // ── Toggle tests ──

    #[test]
    fn test_toggle_view_in_diff_mode() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        let initial = s.side_by_side;
        let _ = s;

        app.handle_key(KeyCode::Char('v'));
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        assert_ne!(s.side_by_side, initial);
    }

    #[test]
    fn test_toggle_wrap_in_view_and_diff_modes() {
        let (_dir, mut app) = test_app();
        assert!(app.config.ui.word_wrap, "wrap defaults on");
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        app.handle_key(KeyCode::Char('w'));
        assert!(!app.config.ui.word_wrap);
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        app.handle_key(KeyCode::Char('w'));
        assert!(app.config.ui.word_wrap);
    }

    fn advanced_diff_app() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(
            &repo,
            "lib.rs",
            b"/* start\n   inside\n*/\nfn a() {}\n",
            "First",
        );
        add_file_commit(
            &repo,
            "lib.rs",
            b"/* start\n   inside2\n*/\nfn b() {}\n",
            "Second",
        );
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut config = Config::default();
        config.theme.name = "catppuccin".into();
        let app = App::new(git_repo, config).unwrap();
        (dir, app)
    }

    #[test]
    fn test_ensure_diff_highlight_uses_full_blob_context() {
        let (_dir, mut app) = advanced_diff_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        assert!(app.advanced_diff());
        app.ensure_diff_highlight();
        let hl = app.diff_highlight.as_ref().expect("highlight filled");
        let (old, new) = (hl.old.as_ref().unwrap(), hl.new.as_ref().unwrap());
        assert_eq!(old.len(), 4);
        // Line 2 sits inside a block comment; only whole-file highlighting
        // knows that.
        let comment = Some(app.palette.syn_comment);
        assert!(new[1].spans.iter().all(|s| s.style.fg == comment));
        assert!(old[1].spans.iter().all(|s| s.style.fg == comment));
    }

    #[test]
    fn test_toggle_diff_color_only_in_diff_mode() {
        let (_dir, mut app) = advanced_diff_app();
        app.handle_key(KeyCode::Char('c'));
        assert!(app.config.ui.advanced_diff, "pick mode ignores c");
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        app.handle_key(KeyCode::Char('c'));
        assert!(!app.config.ui.advanced_diff);
        assert!(!app.advanced_diff());
        app.ensure_diff_highlight();
        assert!(app.diff_highlight.is_none(), "off skips highlighting");
        app.handle_key(KeyCode::Char('c'));
        app.ensure_diff_highlight();
        assert!(app.diff_highlight.is_some());
    }

    #[test]
    fn test_advanced_diff_off_for_plain_palette_and_reset_on_theme() {
        let (_dir, mut app) = advanced_diff_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        app.ensure_diff_highlight();
        assert!(app.diff_highlight.is_some());
        app.handle_ctrl_key(KeyCode::Char('t'));
        assert!(app.diff_highlight.is_none(), "theme cycle drops old colors");
        app.palette = crate::theme::Palette::plain();
        assert!(app.config.ui.advanced_diff);
        assert!(!app.advanced_diff());
    }

    #[test]
    fn test_toggle_wrap_in_pick_mode_does_nothing() {
        let (_dir, mut app) = test_app();
        assert!(matches!(app.mode, Mode::Pick(_)));
        app.handle_key(KeyCode::Char('w'));
        assert!(app.config.ui.word_wrap);
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_toggle_view_in_pick_mode_does_nothing() {
        let (_dir, mut app) = test_app();
        assert!(matches!(app.mode, Mode::Pick(_)));
        app.handle_key(KeyCode::Char('v'));
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    // ── Page scroll tests ──

    fn pick_diff_file(app: &App) -> usize {
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        s.selected_diff_file
    }

    #[test]
    fn test_shift_jk_in_pick_moves_diff_file_cursor() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "a.txt", b"second", "Second");
        add_file_commit(&repo, "b.txt", b"b", "Add b");
        add_file_commit(&repo, "c.txt", b"c", "Add c");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        assert!(matches!(app.mode, Mode::Pick(_)));
        // HEAD touches one file only: J clamps at the end, K at the start.
        assert_eq!(pick_diff_file(&app), 0);
        app.handle_key(KeyCode::Char('J'));
        assert_eq!(pick_diff_file(&app), 0);
        app.handle_key(KeyCode::Char('K'));
        assert_eq!(pick_diff_file(&app), 0);
        // Commit list selection stays on the commit list.
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn test_pick_diff_file_cursor_moves_and_resets_on_commit_change() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"a", "Base");
        {
            // One commit touching two files.
            let mut index = repo.index().unwrap();
            std::fs::write(dir.path().join("x.txt"), b"x").unwrap();
            std::fs::write(dir.path().join("y.txt"), b"y").unwrap();
            index.add_path(std::path::Path::new("x.txt")).unwrap();
            index.add_path(std::path::Path::new("y.txt")).unwrap();
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let sig = repo.signature().unwrap();
            let head = repo.head().unwrap().peel_to_commit().unwrap();
            repo.commit(Some("HEAD"), &sig, &sig, "Two files", &tree, &[&head])
                .unwrap();
        }
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.diff_file_count(), 2);

        app.handle_key(KeyCode::Char('J'));
        assert_eq!(pick_diff_file(&app), 1);
        app.handle_key(KeyCode::Char('J'));
        assert_eq!(pick_diff_file(&app), 1);
        app.handle_key(KeyCode::Char('K'));
        assert_eq!(pick_diff_file(&app), 0);

        // Tab carries the file cursor into Diff mode.
        app.handle_key(KeyCode::Char('J'));
        app.handle_key(KeyCode::Tab);
        let Mode::Diff(d) = &app.mode else {
            panic!("expected diff")
        };
        assert_eq!(d.selected_file, 1);
        app.handle_key(KeyCode::Esc);

        // Esc from Diff restores the Files-panel cursor instead of resetting it.
        assert_eq!(pick_diff_file(&app), 1);

        // Navigating files inside Diff is reflected back in Pick.
        app.handle_key(KeyCode::Tab);
        app.handle_key(KeyCode::Char('h'));
        let Mode::Diff(d) = &app.mode else {
            panic!("expected diff")
        };
        assert_eq!(d.selected_file, 0);
        app.handle_key(KeyCode::Esc);
        assert_eq!(pick_diff_file(&app), 0);

        // Moving to another commit resets the cursor.
        app.handle_key(KeyCode::Char('J'));
        assert_eq!(pick_diff_file(&app), 1);
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(pick_diff_file(&app), 0);
    }

    #[test]
    fn test_pick_set_diff_file_clamps_to_range() {
        let (_dir, mut app) = test_app();
        let Mode::Pick(s) = &mut app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.diff_file_count(), 1);
        s.set_diff_file(99);
        assert_eq!(s.selected_diff_file, 0);
        s.selected_diff = None;
        s.set_diff_file(5);
        assert_eq!(s.selected_diff_file, 0);
    }

    #[test]
    fn test_scroll_up_in_view_does_not_underflow() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"line1\nline2\nline3\n", "A");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        app.handle_key(KeyCode::Char('u'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.scroll, 0);
    }

    // ── Back restores selection ──

    #[test]
    fn test_back_from_view_restores_commit_selection() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('j'));
        let selected_idx = {
            let Mode::Pick(s) = &app.mode else {
                panic!("expected pick")
            };
            s.selected
        };
        assert_eq!(selected_idx, 1);

        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        app.handle_key(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Pick(_)));

        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, selected_idx, "back should restore selection");
    }

    #[test]
    fn test_back_from_diff_restores_commit_selection() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('j'));
        let selected_idx = {
            let Mode::Pick(s) = &app.mode else {
                panic!("expected pick")
            };
            s.selected
        };

        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        app.handle_key(KeyCode::Esc);

        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, selected_idx);
    }

    // ── Switch mode (View <-> Diff) ──

    #[test]
    fn test_switch_mode_view_to_diff_and_back() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);

        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let view_file = s.selected_file;
        let _ = s;

        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));

        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::View(_)));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_file, view_file, "should restore file selection");
    }

    #[test]
    fn test_tab_in_pick_goes_to_diff() {
        let (_dir, mut app) = test_app();
        assert!(matches!(app.mode, Mode::Pick(_)));
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
    }

    #[test]
    fn test_tab_in_pick_diff_shows_current_commit() {
        let (_dir, mut app) = test_app();
        let commit_id = {
            let Mode::Pick(s) = &app.mode else {
                panic!("expected pick")
            };
            let &idx = s.filtered_indices.get(s.selected).unwrap();
            s.commits[idx].id
        };
        app.handle_key(KeyCode::Tab);
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        assert_eq!(s.to.id, commit_id);
    }

    #[test]
    fn test_tab_pick_to_diff_esc_back_to_pick() {
        let (_dir, mut app) = test_app();
        app.handle_key(KeyCode::Char('j'));
        let selected_idx = {
            let Mode::Pick(s) = &app.mode else {
                panic!("expected pick")
            };
            s.selected
        };
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        app.handle_key(KeyCode::Esc);
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, selected_idx);
    }

    // ── Force index / modal ──

    #[test]
    fn test_i_key_in_pick_opens_indexing_modal() {
        use crate::search::modal_state::ModalState;
        let (_dir, mut app) = test_app();
        assert!(matches!(app.mode, Mode::Pick(_)));
        assert!(!app.search_modal.is_open());
        app.handle_key(KeyCode::Char('I'));
        assert!(app.search_modal.is_open());
        assert!(matches!(app.search_modal.state, ModalState::Loading { .. }));
    }

    #[test]
    fn test_typing_i_in_search_modal_does_not_trigger_reindex() {
        use crate::search::modal_state::ModalState;
        let (_dir, mut app) = test_app();
        app.search_modal.open();
        assert!(matches!(app.search_modal.state, ModalState::Typing { .. }));

        app.handle_key(KeyCode::Char('h'));
        assert!(matches!(app.search_modal.state, ModalState::Typing { .. }));
        assert_eq!(app.search_modal.state.input(), "h");

        app.handle_key(KeyCode::Char('i'));
        assert!(
            !matches!(app.search_modal.state, ModalState::Loading { .. }),
            "typing 'i' in Typing state must not trigger reindex (Loading state)",
        );
        assert_eq!(app.search_modal.state.input(), "hi");
        assert!(
            app.index_rx.is_none(),
            "no indexing thread should be spawned"
        );
    }

    // ── Commits cached ──

    #[test]
    fn test_commits_cached_in_app() {
        let (_dir, app) = test_app();
        assert!(!app.store.loaded.is_empty());
        if let Mode::Pick(state) = &app.mode {
            assert_eq!(app.store.loaded.len(), state.commits.len());
        }
    }

    // ── View loads file content ──

    #[test]
    fn test_view_binary_file_shows_binary_content() {
        let (dir, repo) = init_test_repo();
        let binary_content = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        add_file_commit(&repo, "image.png", &binary_content, "Add binary");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let Mode::View(state) = &app.mode else {
            panic!("expected view")
        };
        assert!(matches!(
            state.file_content,
            crate::mode::FileContent::Binary
        ));
    }

    #[test]
    fn test_view_directory_selected_stays_not_loaded() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "src/main.rs", b"fn main() {}", "Initial");

        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let dir_idx = {
            let Mode::View(state) = &app.mode else {
                panic!("expected view")
            };
            state
                .tree
                .iter()
                .position(|e| matches!(e.kind, EntryKind::Directory))
        };

        if let Some(idx) = dir_idx {
            loop {
                let Mode::View(s) = &app.mode else {
                    panic!("expected view")
                };
                let cur = s.selected_file;
                let _ = s;
                if cur == idx {
                    break;
                }
                if idx > cur {
                    app.handle_key(KeyCode::Char('j'));
                } else {
                    app.handle_key(KeyCode::Char('k'));
                }
            }
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            assert!(matches!(
                s.file_content,
                crate::mode::FileContent::NotLoaded
            ));
        }
    }

    // ── Performance integration tests ──

    // ── File tree folding ──

    fn test_app_with_dirs() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"root", "Root file");
        add_file_commit(&repo, "src/main.rs", b"fn main() {}", "Add main");
        add_file_commit(&repo, "src/lib.rs", b"pub fn lib() {}", "Add lib");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let app = App::new(git_repo, Config::default()).unwrap();
        (dir, app)
    }

    fn select_view_path(app: &mut App, path: &str) {
        let Mode::View(state) = &mut app.mode else {
            panic!("expected view mode")
        };
        assert!(state.select_path(path), "path {} not found", path);
    }

    #[test]
    fn test_enter_toggles_directory_fold() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");

        let full_len = {
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            s.visible.len()
        };

        app.handle_key(KeyCode::Enter);
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(s.collapsed.contains("src"));
        assert!(s.visible.len() < full_len);
        assert_eq!(s.selected_entry().unwrap().path, "src");
        let _ = s;

        app.handle_key(KeyCode::Enter);
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(!s.collapsed.contains("src"));
        assert_eq!(s.visible.len(), full_len);
    }

    // ── Changed-file jump (H/L) ──

    fn view_selected_path(app: &App) -> String {
        let Mode::View(state) = &app.mode else {
            panic!("expected view mode")
        };
        state.selected_entry().unwrap().path.clone()
    }

    #[test]
    fn test_arrows_left_right_jump_changes_like_shift_hl() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Right);
        assert_eq!(view_selected_path(&app), "src/lib.rs");
        app.handle_key(KeyCode::Left);
        assert_eq!(view_selected_path(&app), "src/lib.rs", "no earlier change");
        // ↑/↓ still step through the tree one entry at a time.
        app.handle_key(KeyCode::Down);
        assert_ne!(view_selected_path(&app), "src/lib.rs");
    }

    #[test]
    fn test_shift_l_jumps_to_next_changed_file() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        // HEAD commit "Add lib" changed src/lib.rs only.
        app.handle_key(KeyCode::Char('L'));
        assert_eq!(view_selected_path(&app), "src/lib.rs");

        // No further change below: selection stays put.
        app.handle_key(KeyCode::Char('L'));
        assert_eq!(view_selected_path(&app), "src/lib.rs");
    }

    #[test]
    fn test_shift_h_jumps_back_to_previous_changed_file() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src/main.rs");

        app.handle_key(KeyCode::Char('H'));
        assert_eq!(view_selected_path(&app), "src/lib.rs");
    }

    #[test]
    fn test_shift_l_expands_collapsed_dir_to_reach_change() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");
        app.handle_key(KeyCode::Char('h'));
        for _ in 0..5 {
            app.handle_key(KeyCode::Char('k'));
        }

        app.handle_key(KeyCode::Char('L'));
        assert_eq!(view_selected_path(&app), "src/lib.rs");
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(!s.collapsed.contains("src"));
    }

    #[test]
    fn test_shift_l_without_changes_is_noop() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"root", "Root commit");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        // Root commit has no parent, so nothing is marked changed. L must
        // neither move the selection nor scroll the content.
        app.handle_key(KeyCode::Char('L'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_file, 0);
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn test_shift_j_pages_view_content() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src/lib.rs");
        app.handle_key(KeyCode::Enter);

        // J/K page the content pane again; the single-line file clamps
        // scroll to the last line instead of moving the tree selection.
        app.handle_key(KeyCode::Char('J'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(view_selected_path(&app), "src/lib.rs");
        assert_eq!(s.scroll, s.line_count().saturating_sub(1));

        app.handle_key(KeyCode::Char('K'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn test_h_collapses_expanded_directory() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");

        app.handle_key(KeyCode::Char('h'));
        let Mode::View(s) = &app.mode else {
            panic!("expected view, h on dir must not go back")
        };
        assert!(s.collapsed.contains("src"));
    }

    #[test]
    fn test_h_on_collapsed_top_level_dir_goes_back() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");
        app.handle_key(KeyCode::Char('h')); // collapse
        app.handle_key(KeyCode::Char('h')); // no parent → Back
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_h_on_file_goes_back() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "a.txt");
        app.handle_key(KeyCode::Char('h'));
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_l_expands_collapsed_directory_then_steps_in() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");
        app.handle_key(KeyCode::Char('h')); // collapse

        app.handle_key(KeyCode::Char('l')); // expand
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(!s.collapsed.contains("src"));
        assert_eq!(s.selected_entry().unwrap().path, "src");
        let _ = s;

        app.handle_key(KeyCode::Char('l')); // step into first child
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(s.selected_entry().unwrap().path.starts_with("src/"));
    }

    #[test]
    fn test_fold_survives_commit_switch() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "src");
        app.handle_key(KeyCode::Char('h')); // collapse src

        app.handle_ctrl_key(KeyCode::Char('n')); // older commit
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(s.collapsed.contains("src"));
    }

    // ── Debounced file loading ──

    fn expire_pending_load(app: &mut App) {
        assert!(app.pending_view_load.is_some(), "expected a pending load");
        app.pending_view_load = Some(std::time::Instant::now() - VIEW_LOAD_DEBOUNCE);
        app.tick_pending_view_load();
    }

    #[test]
    fn test_view_navigation_defers_file_load() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        // First file loads immediately on entering View
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(matches!(
            s.file_content,
            crate::mode::FileContent::Text { .. }
        ));
        let _ = s;

        select_view_path(&mut app, "src/lib.rs");
        app.handle_key(KeyCode::Char('j')); // → src/main.rs, uncached → debounced
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_entry().unwrap().path, "src/main.rs");
        assert!(matches!(s.file_content, crate::mode::FileContent::Loading));
        assert!(app.pending_view_load.is_some());
        let _ = s;

        expire_pending_load(&mut app);
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let crate::mode::FileContent::Text { raw, .. } = &s.file_content else {
            panic!("expected text content after the debounce elapsed")
        };
        assert!(raw.contains("fn main"));
        assert!(app.pending_view_load.is_none());
    }

    #[test]
    fn test_view_navigation_cache_hit_is_instant() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"aaa", "A");
        add_file_commit(&repo, "b.txt", b"bbb", "B");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter); // View: a.txt loaded + cached

        app.handle_key(KeyCode::Char('j')); // b.txt: debounced
        expire_pending_load(&mut app); // loads + caches b.txt

        app.handle_key(KeyCode::Char('k')); // back to a.txt: cache hit
        assert!(
            app.pending_view_load.is_none(),
            "cached file must not debounce"
        );
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let crate::mode::FileContent::Text { raw, .. } = &s.file_content else {
            panic!("expected cached text content")
        };
        assert!(raw.contains("aaa"));
    }

    #[test]
    fn test_large_file_skips_highlighting() {
        let (dir, repo) = init_test_repo();
        let big = "fn main() { println!(\"hi\"); }\n".repeat(10_000); // ~300KB
        add_file_commit(&repo, "big.rs", big.as_bytes(), "Add big file");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);

        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        let crate::mode::FileContent::Text { highlighted, .. } = &s.file_content else {
            panic!("expected text content")
        };
        assert!(!highlighted.is_empty());
        assert!(
            highlighted
                .iter()
                .flat_map(|line| line.spans.iter())
                .all(|span| span.style.fg.is_none()),
            "oversized file must render as plain text"
        );
    }

    // ── Mouse ──

    fn mouse(
        kind: crossterm::event::MouseEventKind,
        col: u16,
        row: u16,
    ) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: col,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    #[test]
    fn test_mouse_wheel_moves_pick_selection() {
        use crossterm::event::MouseEventKind;
        let (_dir, mut app) = test_app();
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 5, 5));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 1);
        let _ = s;
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 5, 5));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn test_mouse_click_selects_and_folds_tree_entry() {
        use crossterm::event::{MouseButton, MouseEventKind};
        use ratatui::layout::Rect;
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        app.view_tree_area = Some(Rect::new(0, 0, 30, 10));
        app.view_tree_offset = 0;

        let src_row = {
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            let idx = s
                .visible
                .iter()
                .position(|&i| s.tree[i].path == "src")
                .unwrap();
            1 + idx as u16 // +1 for the top border
        };

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, src_row));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_entry().unwrap().path, "src");
        assert!(s.collapsed.contains("src"), "click on dir should fold it");
        let _ = s;

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, src_row));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(!s.collapsed.contains("src"), "second click should unfold");
    }

    #[test]
    fn test_mouse_click_outside_tree_area_ignored() {
        use crossterm::event::{MouseButton, MouseEventKind};
        use ratatui::layout::Rect;
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        app.view_tree_area = Some(Rect::new(0, 0, 30, 10));
        let before = {
            let Mode::View(s) = &app.mode else {
                panic!("expected view")
            };
            s.selected_file
        };
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 50, 5));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.selected_file, before);
    }

    #[test]
    fn test_mouse_double_click_opens_view() {
        use crossterm::event::{MouseButton, MouseEventKind};
        use ratatui::layout::Rect;
        let (_dir, mut app) = test_app();
        app.pick_list_area = Some(Rect::new(0, 0, 40, 10));
        app.pick_list_offset = 0;

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 2));
        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick after single click")
        };
        assert_eq!(s.selected, 1);
        let _ = s;

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 2, 2));
        assert!(matches!(app.mode, Mode::View(_)));
    }

    #[test]
    fn test_pick_scroll_up_moves_cursor_not_list() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let (dir, repo) = init_test_repo();
        for i in 0..30 {
            add_file_commit(&repo, "a.txt", format!("v{i}").as_bytes(), &format!("c{i}"));
        }
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        // Narrow width keeps the commit list full-width (no detail pane).
        let mut terminal = Terminal::new(TestBackend::new(60, 16)).unwrap();
        for _ in 0..20 {
            app.handle_key(KeyCode::Char('j'));
            terminal.draw(|f| app.render(f)).unwrap();
        }
        let bottom_offset = app.pick_list_offset;
        assert!(bottom_offset > 0, "list should have scrolled down");

        app.handle_key(KeyCode::Char('k'));
        terminal.draw(|f| app.render(f)).unwrap();
        assert_eq!(
            app.pick_list_offset, bottom_offset,
            "moving up away from the top padding must not scroll the list"
        );
    }

    // ── Word wrap render tests ──

    fn render_to_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect()
    }

    /// Column-based slice; box-drawing borders are multi-byte so byte
    /// indexing would drift.
    fn cols(line: &str, range: std::ops::Range<usize>) -> String {
        line.chars()
            .skip(range.start)
            .take(range.end - range.start)
            .collect()
    }

    fn wrap_test_app() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"short\n", "A");
        let long = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu\n";
        add_file_commit(&repo, "a.txt", long.as_bytes(), "B");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let app = App::new(git_repo, Config::default()).unwrap();
        (dir, app)
    }

    #[test]
    fn test_view_wraps_long_line_with_blank_gutter() {
        let (_dir, mut app) = wrap_test_app();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        let lines = render_to_lines(&mut app, 70, 12);
        // Content pane starts at column 36; row 4 is the first content row.
        let row1 = cols(&lines[4], 37..69);
        let row2 = cols(&lines[5], 37..69);
        assert!(row1.starts_with("   1 alpha"), "first row: {row1:?}");
        assert!(
            row2.starts_with("     ") && row2.trim_start().starts_with(char::is_alphabetic),
            "continuation row should have a blank gutter: {row2:?}"
        );
        // Line 2 of the file must not appear on the continuation row.
        assert!(
            !row2.contains("   2 "),
            "wrap should not renumber: {row2:?}"
        );

        app.handle_key(KeyCode::Char('w'));
        let lines = render_to_lines(&mut app, 70, 12);
        let row2 = cols(&lines[5], 37..69);
        assert!(
            row2.trim().is_empty(),
            "with wrap off the long line is truncated, not continued: {row2:?}"
        );
    }

    #[test]
    fn test_diff_side_by_side_wrap_keeps_panes_aligned() {
        let (_dir, mut app) = wrap_test_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        let lines = render_to_lines(&mut app, 80, 12);
        // Body rows start after header (3) + tabs (1) + border (1) = row 5.
        let old0 = cols(&lines[5], 0..40);
        let new0 = cols(&lines[5], 40..80);
        assert!(old0.contains("-    1 short"), "old pane: {old0:?}");
        assert!(new0.contains("+    1 alpha"), "new pane: {new0:?}");
        // The new side wraps; the old side pads with a blank row so the
        // next rows stay in step.
        let old1 = cols(&lines[6], 0..40);
        let new1 = cols(&lines[6], 40..80);
        assert!(
            old1.trim_matches(|c| c == '│' || c == ' ').is_empty(),
            "old pad: {old1:?}"
        );
        assert!(
            new1.contains("+      "),
            "new continuation keeps marker: {new1:?}"
        );
    }

    // ── Ask / selection ──

    fn ask_test_app() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.rs", b"l1\nl2\nl3\nl4\nl5\n", "A");
        add_file_commit(&repo, "a.rs", b"l1\nL2\nl3\nl4\nl5\nl6\n", "B: rename l2");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let app = App::new(git_repo, Config::default()).unwrap();
        (dir, app)
    }

    /// Pick → Diff (side-by-side) and render once so the row map exists.
    /// Body rows start at y=5; panes split at x=40.
    fn ask_diff_app() -> (tempfile::TempDir, App) {
        let (dir, mut app) = ask_test_app();
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        render_to_lines(&mut app, 80, 20);
        (dir, app)
    }

    fn drag(app: &mut App, col: u16, from: u16, to: u16) {
        use crossterm::event::{MouseButton, MouseEventKind};
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), col, from));
        app.handle_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), col, to));
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), col, to));
    }

    #[test]
    fn test_drag_selects_new_side_lines_and_builds_context() {
        use crate::ask::context::{AskKind, Side};
        let (_dir, mut app) = ask_diff_app();
        // Aligned rows: 0 l1 | 1 l2→L2 | 2 l3 | 3 l4 | 4 l5 | 5 –→l6
        drag(&mut app, 45, 6, 8);
        let sel = app.selection.clone().expect("selection");
        assert_eq!(sel.side, Some(Side::New));
        assert_eq!(sel.bounds(), (1, 3));
        assert!(!sel.dragging);

        let ctx = app.build_ask_context().unwrap();
        assert_eq!(ctx.kind, AskKind::Selection);
        assert_eq!(ctx.code, "   2 | L2\n   3 | l3\n   4 | l4");
        assert!(ctx.before.contains("l1"));
        assert!(ctx.commit_message.contains("rename l2"));

        // Selected rows render reversed, on the selected pane only.
        use ratatui::backend::TestBackend;
        let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| app.render(f)).unwrap();
        let buf = terminal.backend().buffer();
        let reversed = |x, y| {
            buf[(x, y)]
                .style()
                .add_modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        assert!(reversed(45, 6));
        assert!(!reversed(5, 6));
        assert!(!reversed(45, 9));
    }

    #[test]
    fn test_drag_past_pane_edge_clamps_to_last_visible_line() {
        let (_dir, mut app) = ask_diff_app();
        drag(&mut app, 45, 5, 19);
        assert_eq!(app.selection.as_ref().unwrap().bounds(), (0, 5));
    }

    #[test]
    fn test_click_without_drag_clears_selection() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let (_dir, mut app) = ask_diff_app();
        drag(&mut app, 45, 6, 7);
        assert!(app.selection.is_some());
        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 45, 9));
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 45, 9));
        assert!(app.selection.is_none());
    }

    #[test]
    fn test_esc_clears_selection_before_leaving_diff() {
        let (_dir, mut app) = ask_diff_app();
        drag(&mut app, 45, 6, 7);
        app.handle_key(KeyCode::Esc);
        assert!(app.selection.is_none());
        assert!(matches!(app.mode, Mode::Diff(_)));
        app.handle_key(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_toggle_view_drops_selection() {
        let (_dir, mut app) = ask_diff_app();
        drag(&mut app, 45, 6, 7);
        app.handle_key(KeyCode::Char('v'));
        render_to_lines(&mut app, 80, 20);
        assert!(app.selection.is_none());
    }

    // ── Selection copy ──

    /// Drag over logical rows `from..=to` of a single (non-split) pane,
    /// using the row map captured by the last render.
    fn drag_rows(app: &mut App, from: u16, to: u16) {
        let inner = app.content_rows.as_ref().expect("row map").inner;
        drag(app, inner.x + 2, inner.y + from, inner.y + to);
    }

    #[test]
    fn test_drag_copies_selected_side_and_shows_notice() {
        let (_dir, mut app) = ask_diff_app();
        drag(&mut app, 45, 6, 8);
        assert_eq!(app.pending_clipboard.as_deref(), Some("L2\nl3\nl4"));
        assert_eq!(app.notice(), Some("copied 3 lines"));
        let lines = render_to_lines(&mut app, 80, 20);
        assert!(lines.iter().any(|l| l.contains("[✓] copied 3 lines")));
    }

    #[test]
    fn test_drag_copies_unified_diff_with_markers() {
        let (_dir, mut app) = ask_diff_app();
        app.handle_key(KeyCode::Char('v'));
        render_to_lines(&mut app, 80, 20);
        // Unified rows: 0 l1 | 1 -l2 | 2 +L2 | 3 l3 ...
        drag_rows(&mut app, 1, 3);
        assert_eq!(app.pending_clipboard.as_deref(), Some("-l2\n+L2\n l3"));
    }

    #[test]
    fn test_drag_copies_view_file_lines() {
        let (_dir, mut app) = ask_test_app();
        app.handle_key(KeyCode::Enter);
        assert!(matches!(app.mode, Mode::View(_)));
        render_to_lines(&mut app, 80, 20);
        drag_rows(&mut app, 1, 2);
        assert_eq!(app.pending_clipboard.as_deref(), Some("L2\nl3"));
        assert_eq!(app.notice(), Some("copied 2 lines"));
    }

    #[test]
    fn test_copy_on_select_off_waits_for_y() {
        let (_dir, mut app) = ask_diff_app();
        app.config.ui.copy_on_select = false;
        drag(&mut app, 45, 6, 6);
        assert!(app.pending_clipboard.is_none());
        assert!(app.notice().is_none());
        // Wide enough that the trailing hints aren't truncated.
        let lines = render_to_lines(&mut app, 220, 20);
        assert!(lines.iter().any(|l| l.contains("[y] copy")));
        render_to_lines(&mut app, 80, 20);

        app.handle_key(KeyCode::Char('y'));
        assert_eq!(app.pending_clipboard.as_deref(), Some("L2"));
        assert_eq!(app.notice(), Some("copied 1 line"));
    }

    #[test]
    fn test_y_without_selection_hints_and_click_does_not_copy() {
        use crossterm::event::{MouseButton, MouseEventKind};
        let (_dir, mut app) = ask_diff_app();
        app.handle_key(KeyCode::Char('y'));
        assert!(app.pending_clipboard.is_none());
        assert!(app.notice().unwrap().contains("drag"));

        app.handle_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 45, 6));
        app.handle_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 45, 6));
        assert!(app.pending_clipboard.is_none());
    }

    #[test]
    fn test_notice_expires() {
        let (_dir, mut app) = ask_diff_app();
        app.notice = Some(("old".into(), Instant::now() - NOTICE_TTL));
        assert!(app.notice().is_none());
        assert!(app.notice_pending());
        app.expire_notice();
        assert!(!app.notice_pending());
    }

    #[test]
    fn test_ask_without_provider_shows_setup_hint_then_esc_closes() {
        use crate::ask::panel::PanelStatus;
        let (_dir, mut app) = ask_diff_app();
        app.handle_key(KeyCode::Char('a'));
        assert_eq!(app.ask_panel.status, PanelStatus::Failed);
        let err = app.ask_panel.error.clone().unwrap();
        assert!(err.contains("[ask.providers."), "{err}");
        assert!(app.ask_panel.title.starts_with("page · a.rs"));

        // The drawer takes the lower part of the body.
        let lines = render_to_lines(&mut app, 80, 30);
        assert!(lines.iter().any(|l| l.contains(" Ask ")));
        assert!(app.ask_panel_area.is_some());

        app.handle_key(KeyCode::Esc);
        assert!(!app.ask_panel.is_open());
        assert!(matches!(app.mode, Mode::Diff(_)));
    }

    #[test]
    fn test_jk_scroll_answer_in_diff_while_panel_open() {
        let (_dir, mut app) = ask_diff_app();
        app.handle_key(KeyCode::Char('a'));
        assert!(app.ask_panel.is_open());
        app.ask_panel.follow = false;
        app.ask_panel.scroll = 5;
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(app.ask_panel.scroll, 4);
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(app.ask_panel.scroll, 5);
        // [/] page by the panel height (default viewport before a render).
        let page = app.ask_panel.page();
        assert!(page > 1);
        app.handle_key(KeyCode::Char('['));
        assert_eq!(app.ask_panel.scroll, 5 - page.min(5));
        app.handle_key(KeyCode::Char(']'));
        assert_eq!(app.ask_panel.scroll, 5 - page.min(5) + page);
        // h/l keep navigating files.
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.selected_file, 0);

        // Closed panel: j/k scroll the diff again.
        app.handle_key(KeyCode::Esc);
        app.handle_key(KeyCode::Char('j'));
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.scroll, 1);
    }

    #[test]
    fn test_arrows_page_diff_like_shift_jk() {
        let (_dir, mut app) = test_app_with_repo_long_diff();
        let state = |app: &App| match &app.mode {
            Mode::Diff(s) => (s.scroll, s.selected_file),
            _ => panic!(),
        };
        app.handle_key(KeyCode::Down);
        let paged = state(&app);
        app.handle_key(KeyCode::Up);
        app.handle_key(KeyCode::Char('J'));
        assert_eq!(state(&app), paged);
        assert!(paged.0 > 1, "page step: {paged:?}");
        assert_eq!(paged.1, 0, "arrows no longer change file");
        app.handle_key(KeyCode::Up);
        assert_eq!(state(&app), (0, 0));
    }

    fn test_app_with_repo_long_diff() -> (tempfile::TempDir, App) {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"x\n", "A");
        let long: String = (0..60).map(|i| format!("line {i}\n")).collect();
        add_file_commit(&repo, "a.txt", long.as_bytes(), "B");
        add_file_commit(&repo, "b.txt", b"b\n", "C");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        // Select commit B (a.txt) and open its diff.
        app.handle_key(KeyCode::Char('j'));
        app.handle_key(KeyCode::Tab);
        assert!(matches!(app.mode, Mode::Diff(_)));
        (dir, app)
    }

    #[test]
    fn test_jk_scroll_diff_content_by_one_line() {
        let (_dir, mut app) = ask_diff_app();
        let scroll = |app: &App| match &app.mode {
            Mode::Diff(s) => (s.scroll, s.selected_file),
            _ => panic!(),
        };
        app.handle_key(KeyCode::Char('j'));
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(scroll(&app), (2, 0));
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(scroll(&app), (1, 0));
        app.handle_key(KeyCode::Char('k'));
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(scroll(&app), (0, 0));
        // Clamped to the last diff line (7 lines here).
        for _ in 0..20 {
            app.handle_key(KeyCode::Char('j'));
        }
        assert_eq!(scroll(&app), (6, 0));
    }

    #[test]
    fn test_jk_still_move_tree_in_view_while_panel_open() {
        let (_dir, mut app) = test_app_with_dirs();
        app.handle_key(KeyCode::Enter);
        app.ask_panel.fail("t".into(), String::new(), "e".into());
        let before = match &app.mode {
            Mode::View(s) => s.selected_file,
            _ => panic!(),
        };
        app.handle_key(KeyCode::Char('j'));
        let Mode::View(s) = &app.mode else { panic!() };
        assert_eq!(s.selected_file, before + 1);
    }

    /// Stand-in for a provider: a fixed endpoint plus a fake stream.
    fn fake_ask(app: &mut App, answer: &str) -> (Endpoint, ChatRequest) {
        use crate::ask::provider::KeySource;
        use crate::ask::AskMessage;
        let endpoint = Endpoint {
            provider: "fake".into(),
            base_url: "http://127.0.0.1:9".into(),
            model: "m".into(),
            api_key: None,
            key_source: KeySource::None,
        };
        let ctx = app.build_ask_context().unwrap();
        let request = ChatRequest {
            messages: prompt::build_messages(&ctx, &app.config.ask, Detail::Normal),
            max_tokens: 10,
            temperature: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        app.ask_panel.start(ctx.title(), endpoint.label(), rx);
        app.ask_panel.cache_key = Some(AnswerCache::key(&endpoint, &request));
        app.last_ask = Some((ctx.title(), endpoint.clone(), request.clone()));
        tx.send(AskMessage::Delta(answer.into())).unwrap();
        tx.send(AskMessage::Done { truncated: false }).unwrap();
        app.drain_ask_messages();
        (endpoint, request)
    }

    #[test]
    fn test_reopening_same_request_is_served_from_cache() {
        use crate::ask::panel::PanelStatus;
        let (_dir, mut app) = ask_diff_app();
        let (endpoint, request) = fake_ask(&mut app, "## 요약\n- cached answer");
        assert_eq!(app.ask_cache.len(), 1);
        assert!(!app.ask_panel.cached);

        app.handle_key(KeyCode::Esc);
        assert!(!app.ask_panel.is_open());
        app.start_ask("again".into(), endpoint.clone(), request.clone(), false);
        assert_eq!(app.ask_panel.status, PanelStatus::Done);
        assert!(app.ask_panel.cached);
        assert_eq!(app.ask_panel.text, "## 요약\n- cached answer");
        assert!(!app.ask_panel.rendered.is_empty());
        let lines = render_to_lines(&mut app, 80, 30);
        assert!(lines.iter().any(|l| l.contains("cached")));

        // A different request (here: another detail level) misses.
        let mut other = request.clone();
        other.max_tokens = 99;
        app.start_ask("other".into(), endpoint, other, false);
        assert!(app.ask_panel.is_streaming());
        assert!(!app.ask_panel.cached);
    }

    #[test]
    fn test_retry_after_failed_ask_does_not_replay_previous_request() {
        let (_dir, mut app) = ask_diff_app();
        fake_ask(&mut app, "answer about the page");
        assert!(app.last_ask.is_some());
        // Old-pane selection on an added-only row: no code on that side.
        drag(&mut app, 5, 10, 10);
        app.handle_key(KeyCode::Char('a'));
        assert_eq!(
            app.ask_panel.error.as_deref(),
            Some("the selection has no code on this side")
        );
        assert!(app.last_ask.is_none());
        app.handle_key(KeyCode::Char('r'));
        assert!(
            !app.ask_panel.is_streaming(),
            "r must not resend the old request"
        );
        assert!(app.ask_panel.error.is_some());
    }

    #[test]
    fn test_closed_panel_rect_does_not_swallow_pick_mouse() {
        use crossterm::event::MouseEventKind;
        let (_dir, mut app) = ask_test_app();
        app.handle_key(KeyCode::Tab); // Pick → Diff
        app.handle_key(KeyCode::Tab); // Diff → View, panel can stay open
        render_to_lines(&mut app, 80, 30);
        app.handle_key(KeyCode::Char('a'));
        render_to_lines(&mut app, 80, 30);
        let panel = app.ask_panel_area.expect("panel drawn");
        app.back();
        assert!(matches!(app.mode, Mode::Pick(_)));
        assert!(!app.ask_panel.is_open());
        // Even before the next frame, the stale rect must not capture input.
        let before = match &app.mode {
            Mode::Pick(s) => s.selected,
            _ => unreachable!(),
        };
        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 5, panel.y + 1));
        let Mode::Pick(s) = &app.mode else { panic!() };
        assert_eq!(s.selected, before + 1);
        render_to_lines(&mut app, 80, 30);
        assert!(app.ask_panel_area.is_none());
    }

    #[test]
    fn test_retry_bypasses_cache_and_failed_streams_are_not_cached() {
        use crate::ask::AskMessage;
        let (_dir, mut app) = ask_diff_app();
        fake_ask(&mut app, "first");
        // r forces a fresh request even though the answer is cached.
        app.handle_key(KeyCode::Char('r'));
        assert!(app.ask_panel.is_streaming());
        assert!(!app.ask_panel.cached);

        // A failed stream leaves the cache untouched.
        let (tx, rx) = std::sync::mpsc::channel();
        app.ask_panel.start("t".into(), "l".into(), rx);
        app.ask_panel.cache_key = Some(42);
        tx.send(AskMessage::Failed("boom".into())).unwrap();
        app.drain_ask_messages();
        assert_eq!(app.ask_cache.len(), 1);
    }

    #[test]
    fn test_diff_page_context_covers_visible_lines() {
        let (_dir, mut app) = ask_diff_app();
        let ctx = app.build_ask_context().unwrap();
        assert!(ctx.is_diff);
        assert!(ctx.code.contains("-    2 | l2"));
        assert!(ctx.code.contains("+    6 | l6"));
        // Scrolled past the first lines, they drop out of the page.
        if let Mode::Diff(s) = &mut app.mode {
            s.scroll = 2;
        }
        render_to_lines(&mut app, 80, 20);
        let ctx = app.build_ask_context().unwrap();
        assert!(!ctx.code.contains("| l1"), "{}", ctx.code);
    }

    #[test]
    fn test_view_selection_context_uses_file_lines() {
        let (_dir, mut app) = ask_test_app();
        app.handle_key(KeyCode::Enter);
        select_view_path(&mut app, "a.rs");
        app.load_view_file();
        render_to_lines(&mut app, 80, 20);
        // View content rows start at y=4 (header 3 + border 1), x past the tree.
        drag(&mut app, 50, 5, 6);
        let ctx = app.build_ask_context().unwrap();
        assert_eq!(ctx.code, "   2 | L2\n   3 | l3");
        assert!(!ctx.is_diff);
    }

    #[test]
    fn test_mouse_wheel_scrolls_view_content() {
        use crossterm::event::MouseEventKind;
        use ratatui::layout::Rect;
        let (dir, repo) = init_test_repo();
        let content = (0..50).map(|i| format!("line {}\n", i)).collect::<String>();
        add_file_commit(&repo, "a.txt", content.as_bytes(), "A");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);
        app.view_tree_area = Some(Rect::new(0, 0, 30, 10));
        app.view_content_area = Some(Rect::new(30, 0, 50, 10));

        app.handle_mouse(mouse(MouseEventKind::ScrollDown, 40, 5));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.scroll, 3);
        let _ = s;
        app.handle_mouse(mouse(MouseEventKind::ScrollUp, 40, 5));
        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert_eq!(s.scroll, 0);
    }

    #[test]
    fn test_paging_triggers_on_near_end() {
        let (dir, _repo) = init_test_repo_with_n_commits(300);
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();

        // Initial load: 200 (batch_size)
        assert_eq!(app.store.loaded.len(), 200);
        assert!(!app.store.exhausted);

        // Navigate to near end (absolute idx ~150 + 50 >= 200 → triggers prefetch)
        for _ in 0..150 {
            app.handle_key(KeyCode::Char('j'));
        }
        // After reaching near end, loaded count should have increased
        assert!(app.store.loaded.len() > 200 || app.store.exhausted);
    }

    #[test]
    fn test_diff_cache_hit_on_cursor_move() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"first", "First");
        add_file_commit(&repo, "a.txt", b"second", "Second");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();

        // Move down (to commit 1) — diff computed and cached
        app.handle_key(KeyCode::Char('j'));
        // Move up (back to commit 0) — should compute new diff
        app.handle_key(KeyCode::Char('k'));

        let Mode::Pick(s) = &app.mode else {
            panic!("expected pick")
        };
        assert!(s.selected_diff.is_some());
    }

    #[test]
    fn test_tree_cache_hit_on_view_reentry() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "src/main.rs", b"fn main() {}", "Initial");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();

        // Enter view (populates tree cache)
        app.handle_key(KeyCode::Enter);
        // Back to pick
        app.handle_key(KeyCode::Esc);
        // Enter view again (should cache hit)
        app.handle_key(KeyCode::Enter);

        let Mode::View(s) = &app.mode else {
            panic!("expected view")
        };
        assert!(!s.tree.is_empty());
    }

    // ── File history ──

    /// Pick → View (Third commit) → Diff, with a.txt selected.
    fn history_ready_app() -> (tempfile::TempDir, App) {
        let (dir, mut app) = test_app();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        assert_eq!(s.selected_path(), Some("a.txt"));
        (dir, app)
    }

    /// Run a pending debounced History load now.
    fn settle_history(app: &mut App) {
        if app.pending_history_load.is_some() {
            app.pending_history_load = Some(Instant::now() - VIEW_LOAD_DEBOUNCE);
            app.tick_pending_history_load();
        }
    }

    fn history_of(app: &App) -> &FileHistory {
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        s.history.as_deref().expect("history open")
    }

    #[test]
    fn test_history_opens_with_file_commits_and_unified_diff() {
        let (_dir, mut app) = history_ready_app();
        app.handle_key(KeyCode::Char('H'));
        let hist = history_of(&app);
        assert_eq!(hist.path, "a.txt");
        let msgs: Vec<&str> = hist
            .entries
            .iter()
            .map(|e| e.commit.message.as_str())
            .collect();
        assert_eq!(msgs, vec!["Third commit", "First commit"]);
        assert_eq!(hist.selected, 0, "current commit preselected");
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert!(!s.side_by_side);
        assert_eq!(s.diff_result.files.len(), 1);
    }

    #[test]
    fn test_history_jk_moves_commits_and_esc_restores_diff() {
        let (_dir, mut app) = history_ready_app();
        let origin = app.mode.clone();
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(history_of(&app).selected, 1);
        settle_history(&mut app);
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.to.message, "First commit");
        assert_eq!(s.diff_result.files.len(), 1, "root commit diffs vs empty");
        // Clamped at the oldest entry.
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(history_of(&app).selected, 1);
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(history_of(&app).selected, 0);

        app.handle_key(KeyCode::Esc);
        assert_eq!(app.mode, origin);
    }

    #[test]
    fn test_history_esc_returns_to_diff_not_pick() {
        let (_dir, mut app) = history_ready_app();
        let origin = app.mode.clone();
        app.handle_key(KeyCode::Char('H'));
        // File/mode keys are inert inside History.
        for code in [KeyCode::Char('l'), KeyCode::Char('h'), KeyCode::Tab] {
            app.handle_key(code);
            history_of(&app);
        }
        app.handle_key(KeyCode::Esc);
        assert_eq!(app.mode, origin);
        app.handle_key(KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Pick(_)));
    }

    #[test]
    fn test_history_ctrl_np_move_commits() {
        let (_dir, mut app) = history_ready_app();
        app.handle_key(KeyCode::Char('H'));
        app.handle_ctrl_key(KeyCode::Char('n'));
        assert_eq!(history_of(&app).selected, 1);
        app.handle_ctrl_key(KeyCode::Char('p'));
        assert_eq!(history_of(&app).selected, 0);
    }

    #[test]
    fn test_history_renders_list_and_click_selects() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (_dir, mut app) = history_ready_app();
        app.handle_key(KeyCode::Char('H'));
        let lines = render_to_lines(&mut app, 100, 20);
        let text = lines.join("\n");
        assert!(text.contains("HISTORY: a.txt"));
        assert!(text.contains("2 commits"));
        assert!(text.contains("Third commit"));
        let area = app.history_list_area.expect("list area recorded");
        assert_eq!(area.width, 50, "list takes half the width");

        // Second list row (inside the border) → older entry.
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: area.x + 2,
            row: area.y + 2,
            modifiers: KeyModifiers::NONE,
        });
        assert_eq!(history_of(&app).selected, 1);
    }

    #[test]
    fn test_history_l_opens_selected_commit_diff() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one\n", "Add a");
        add_file_commit(&repo, "b.txt", b"x\n", "Add b");
        add_file_commit(&repo, "a.txt", b"two\n", "Edit a");
        add_file_commit(&repo, "c.txt", b"y\n", "Add c");
        add_file_commit(&repo, "a.txt", b"three\n", "Edit a again");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        app.handle_key(KeyCode::Char('v')); // origin layout: unified
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j')); // "Edit a"

        app.handle_key(KeyCode::Char('L'));
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        assert!(s.history.is_none());
        assert_eq!(s.to.message, "Edit a");
        assert_eq!(s.from.message, "Add b", "first parent");
        assert_eq!(s.selected_path(), Some("a.txt"));
        assert!(!s.side_by_side, "origin layout kept");

        // From there Esc goes to Pick on that commit, like any commit diff.
        app.handle_key(KeyCode::Esc);
        let Mode::Pick(p) = &app.mode else {
            panic!("expected pick")
        };
        assert_eq!(p.commits[p.filtered_indices[p.selected]].message, "Edit a");
    }

    #[test]
    fn test_history_l_on_root_commit_shows_all_added_files() {
        let (dir, repo) = init_test_repo();
        add_file_commit(&repo, "a.txt", b"one\n", "Add a");
        add_file_commit(&repo, "a.txt", b"two\n", "Edit a");
        let git_repo = GitRepo::open(dir.path()).unwrap();
        let mut app = App::new(git_repo, Config::default()).unwrap();
        app.handle_key(KeyCode::Enter);
        app.handle_key(KeyCode::Tab);
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j')); // root "Add a"
        app.handle_key(KeyCode::Char('L'));
        let Mode::Diff(s) = &app.mode else {
            panic!("expected diff")
        };
        assert!(s.history.is_none());
        assert_eq!(s.to.message, "Add a");
        assert_eq!(s.selected_path(), Some("a.txt"));
    }

    #[test]
    fn test_history_jk_defers_diff_until_settled() {
        let (_dir, mut app) = history_ready_app();
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(history_of(&app).selected, 1, "cursor moves at once");
        assert!(app.pending_history_load.is_some());
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.to.message, "Third commit", "diff waits for the debounce");

        // Not yet due: nothing loads.
        app.tick_pending_history_load();
        assert!(app.pending_history_load.is_some());

        settle_history(&mut app);
        assert!(app.pending_history_load.is_none());
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.to.message, "First commit");
    }

    #[test]
    fn test_history_back_and_forth_settles_without_reload() {
        let (_dir, mut app) = history_ready_app();
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j'));
        app.handle_key(KeyCode::Char('k'));
        settle_history(&mut app);
        let Mode::Diff(s) = &app.mode else { panic!() };
        assert_eq!(s.to.message, "Third commit");
        assert_eq!(history_of(&app).selected, 0);
    }

    #[test]
    fn test_history_exit_drops_pending_load() {
        let (_dir, mut app) = history_ready_app();
        let origin = app.mode.clone();
        app.handle_key(KeyCode::Char('H'));
        app.handle_key(KeyCode::Char('j'));
        app.handle_key(KeyCode::Esc);
        assert!(app.pending_history_load.is_none());
        assert_eq!(app.mode, origin);
    }
}
