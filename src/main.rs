use anyhow::Result;
use clap::Parser;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind, KeyModifiers,
};
use gluck::app::App;
use gluck::cli::{Cli, Commands};
use gluck::config::Config;
use gluck::debug;
use gluck::git::repo::GitRepo;
use std::path::PathBuf;
use std::time::Duration;

fn main() -> Result<()> {
    let cli = Cli::parse();

    debug::init_logging(&cli.log_level);
    // turbovec defaults to eprintln!, which would corrupt the TUI alternate screen.
    turbovec::set_warning_hook(Some(|msg| tracing::warn!(target: "turbovec", "{msg}")));

    let path = cli
        .path
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    let repo = match GitRepo::open(&path) {
        Ok(r) => r,
        Err(_) => {
            eprintln!("fatal: not a git repository: {}", path.display());
            std::process::exit(1);
        }
    };

    match cli.command {
        Some(Commands::Index {
            force,
            batch_size,
            max_file_bytes,
        }) => {
            let opts = gluck::search::indexer::IndexOptions {
                force,
                batch_size,
                max_file_bytes,
            };
            gluck::search::indexer::build_index(&repo, &path, &opts, |msg| eprintln!("{}", msg))
                .map_err(|e| anyhow::anyhow!("index error: {}", e))?;
            return Ok(());
        }
        Some(Commands::Ignore { force }) => {
            use gluck::search::glcignore::{write_default, WriteOutcome, FILE_NAME};
            let root = repo
                .repository()
                .workdir()
                .map(PathBuf::from)
                .unwrap_or_else(|| path.clone());
            let target = root.join(FILE_NAME);
            match write_default(&root, force)? {
                WriteOutcome::Created => eprintln!("created {}", target.display()),
                WriteOutcome::Overwritten => eprintln!("overwrote {}", target.display()),
                WriteOutcome::Exists => {
                    eprintln!(
                        "{} already exists; use --force to overwrite",
                        target.display()
                    );
                    std::process::exit(1);
                }
            }
            eprintln!("edit it as needed, then run `glc index` to rebuild");
            return Ok(());
        }
        Some(Commands::Report {
            fixtures,
            out,
            warmup,
            iters,
            limit,
            params,
        }) => {
            let mut search_params = gluck::search::params::SearchParams::default();
            for p in &params {
                if let Err(e) = search_params.set(p) {
                    eprintln!("report error: --param {e}");
                    std::process::exit(2);
                }
            }
            let opts = gluck::search::report::ReportOptions {
                fixtures_path: PathBuf::from(fixtures),
                out_markdown: out.map(PathBuf::from),
                warmup,
                iters,
                limit,
                params: search_params,
            };
            match gluck::search::report::run(&repo, &path, &opts) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    eprintln!("report error: {}", e);
                    if matches!(
                        e,
                        gluck::search::report::ReportError::Search(
                            gluck::search::SearchError::IndexNotFound(_)
                        )
                    ) {
                        eprintln!("hint: run `glc index` first");
                    }
                    std::process::exit(1);
                }
            }
        }
        Some(Commands::Diagnose { query, limit }) => {
            if let Err(e) = gluck::search::diagnose::run(&path, &query, limit) {
                eprintln!("diagnose error: {}", e);
                if matches!(e, gluck::search::SearchError::IndexNotFound(_)) {
                    eprintln!("hint: run `glc index` first");
                }
                std::process::exit(1);
            }
            return Ok(());
        }
        None => {}
    }

    let config = Config::load_or_default();
    let mut app = App::new(repo, config)?;
    if cli.debug {
        app.debug_overlay = true;
    }

    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), EnableMouseCapture);
    let result = run_app(&mut terminal, &mut app);
    let _ = crossterm::execute!(std::io::stdout(), DisableMouseCapture);
    ratatui::restore();
    result
}

fn run_app(terminal: &mut ratatui::DefaultTerminal, app: &mut App) -> Result<()> {
    // Last frame, to repaint cells wide graphemes leave behind.
    let mut prev_frame: Option<ratatui::buffer::Buffer> = None;
    loop {
        if app.needs_clear {
            terminal.clear()?;
            app.needs_clear = false;
            prev_frame = None;
        }
        terminal.draw(|f| {
            app.render(f);
            if let Some(prev) = &prev_frame {
                gluck::ui::repaint::force_wide_trails(prev, f.buffer_mut());
            }
            prev_frame = Some(f.buffer_mut().clone());
        })?;

        app.poll_repo_watch();

        if app.is_indexing() {
            app.drain_index_messages();
            app.drain_engine_messages();
        }
        app.drain_search_results();
        app.drain_ask_messages();

        let timeout = if app.is_indexing() || app.ask_streaming() {
            Duration::from_millis(80)
        } else if app.notice_pending() {
            // Wake up to clear the footer notice once it expires.
            Duration::from_millis(250)
        } else if app.has_pending_load() {
            // Wake up soon enough to run the debounced file load.
            Duration::from_millis(30)
        } else {
            Duration::from_secs(1)
        };
        if event::poll(timeout)? {
            read_and_dispatch(app)?;
        }
        app.tick_pending_view_load();
        app.tick_pending_history_load();
        flush_clipboard(app);
        // The next iteration redraws without the expired notice.
        app.expire_notice();

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

/// Write queued selection text to the terminal clipboard via OSC 52. The
/// terminal gives no acknowledgement, so failures are only logged.
fn flush_clipboard(app: &mut App) {
    let Some(text) = app.pending_clipboard.take() else {
        return;
    };
    let copy = crossterm::clipboard::CopyToClipboard::to_clipboard_from(text);
    if let Err(e) = crossterm::execute!(std::io::stdout(), copy) {
        tracing::warn!("clipboard copy failed: {e}");
    }
}

fn read_and_dispatch(app: &mut App) -> Result<()> {
    match event::read()? {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                app.handle_ctrl_key(key.code);
            } else {
                app.handle_key(key.code);
            }
        }
        Event::Mouse(mouse) => app.handle_mouse(mouse),
        _ => {}
    }
    Ok(())
}
