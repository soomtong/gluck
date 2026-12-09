//! File History panel (`H` in Diff): commits that changed one file on the
//! left half, that commit's unified diff of the file on the right half.

use crate::app::App;
use crate::mode::Mode;
use crate::selection::{ContentRows, ContentTarget};
use crate::ui::diff::{render_unified, DiffColors};
use crate::ui::pick::format_commit_line;
use crate::ui::{ask_panel, layout};
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};

pub fn render_history(frame: &mut ratatui::Frame, area: Rect, app: &mut App) {
    let (header, body, footer) = layout::app_layout(area);
    let (body, ask_area) = ask_panel::split(body, app.ask_panel.is_open());
    app.ensure_diff_highlight();
    let mut content_rows = None;
    let mut list_geometry = None;

    if let Mode::Diff(state) = &app.mode {
        if let Some(hist) = &state.history {
            let palette = &app.palette;
            let title = format!("HISTORY: {}", hist.path);
            let timestamp = layout::format_header_date(state.to.date);
            layout::render_header(
                frame,
                header,
                palette,
                &title,
                &timestamp,
                Some(&state.to.message),
            );

            let [list_area, diff_area] =
                Layout::horizontal([Constraint::Ratio(1, 2), Constraint::Ratio(1, 2)]).areas(body);

            let items: Vec<ListItem> = hist
                .entries
                .iter()
                .map(|e| ListItem::new(format_commit_line(&e.commit, palette)))
                .collect();
            let list = List::new(items)
                .block(
                    Block::bordered()
                        .title(format!(" {} commits ", hist.entries.len()))
                        .border_style(Style::new().fg(palette.border)),
                )
                .highlight_style(palette.highlight_style())
                .scroll_padding(3);
            let mut list_state = ListState::default()
                .with_offset(app.history_list_offset)
                .with_selected(Some(hist.selected));
            frame.render_stateful_widget(list, list_area, &mut list_state);
            list_geometry = Some((list_area, list_state.offset()));

            frame.render_widget(Clear, diff_area);
            match state.diff_result.files.first() {
                Some(file) if !file.lines.is_empty() => {
                    let target = ContentTarget::Diff {
                        to: state.to.id,
                        file: 0,
                        side_by_side: false,
                    };
                    let selection = app.selection.as_ref().filter(|s| s.target == target);
                    let colors = DiffColors {
                        palette,
                        advanced: app.diff_highlight.as_ref().filter(|_| app.advanced_diff()),
                    };
                    let rows = render_unified(
                        frame,
                        diff_area,
                        file,
                        state.scroll,
                        app.config.ui.word_wrap,
                        colors,
                        selection,
                    );
                    content_rows = Some(ContentRows {
                        target,
                        inner: diff_area.inner(Margin::new(1, 1)),
                        panes: None,
                        rows,
                    });
                }
                _ => {
                    let empty = Paragraph::new(Line::styled(
                        " No textual changes (binary or mode change)",
                        Style::new().fg(palette.dim),
                    ))
                    .block(Block::bordered().border_style(Style::new().fg(palette.border)));
                    frame.render_widget(empty, diff_area);
                }
            }
        }
    }

    if let Some((area, offset)) = list_geometry {
        app.history_list_area = Some(area);
        app.history_list_offset = offset;
    }
    app.content_rows = content_rows;
    if let Some(area) = ask_area {
        ask_panel::render(frame, area, app);
    } else {
        app.ask_panel_area = None;
    }

    // With the answer panel open, j/k scroll it instead (see ask_hints).
    let list_keys = if app.ask_panel.is_open() {
        "[↑/↓/^P/^N]"
    } else {
        "[j/k/↑/↓]"
    };
    let mut hints = vec![
        (list_keys, "commit"),
        ("[u/d]", "scroll"),
        ("[J/K]", "page"),
        ("[w]", "wrap"),
        ("[c]", "color"),
        ("[L]", "commit diff"),
        ("[Esc]", "back"),
    ];
    hints.extend(layout::ask_hints(app));
    if app.repo_changed {
        hints.push(("[!]", "repo changed"));
    }
    let hints = layout::with_notice(app, hints);
    layout::render_footer(frame, footer, &app.palette, &hints);
}
