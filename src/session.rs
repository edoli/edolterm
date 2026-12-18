use crate::config::{Profile, Settings};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::{
    Term,
    event::{Event, EventListener, WindowSize},
    event_loop::{EventLoop, EventLoopSender, Msg},
    grid::{Dimensions, Scroll},
    sync::FairMutex,
    term::{Config, Osc52, TermMode},
    tty,
    vte::ansi::{CursorShape, CursorStyle},
};
use anyhow::{Context, Result};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[path = "session/working_directory.rs"]
mod working_directory;

#[path = "session/startup.rs"]
pub mod startup;

#[cfg(windows)]
#[path = "session/windows_pty.rs"]
pub(crate) mod windows_pty;

#[derive(Clone)]
pub struct EventProxy {
    pub(crate) tx: async_channel::Sender<Event>,
    pub(crate) pending: Arc<AtomicBool>,
}

impl EventListener for EventProxy {
    fn send_event(&self, event: Event) {
        if matches!(event, Event::Wakeup) && self.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = self.tx.try_send(event);
    }
}

pub type Terminal = Term<EventProxy>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
    pub cell_width: u16,
    pub cell_height: u16,
}
impl Default for GridSize {
    fn default() -> Self {
        Self {
            cols: 100,
            rows: 30,
            cell_width: 9,
            cell_height: 21,
        }
    }
}
impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}
impl From<GridSize> for WindowSize {
    fn from(s: GridSize) -> Self {
        Self {
            num_cols: s.cols as u16,
            num_lines: s.rows as u16,
            cell_width: s.cell_width,
            cell_height: s.cell_height,
        }
    }
}

pub struct Session {
    pub terminal: Arc<FairMutex<Terminal>>,
    cwd: working_directory::WorkingDirectory,
    pub size: GridSize,
    pub pending: Arc<AtomicBool>,
    sender: EventLoopSender,
    pub completed: async_channel::Receiver<()>,
}

pub fn term_config(settings: &Settings) -> Config {
    Config {
        scrolling_history: settings.scrollback,
        default_cursor_style: CursorStyle {
            shape: CursorShape::Beam,
            blinking: true,
        },
        kitty_keyboard: false,
        osc52: if settings.allow_osc52 {
            Osc52::OnlyCopy
        } else {
            Osc52::Disabled
        },
        ..Config::default()
    }
}

impl Session {
    pub fn start(
        profile: Profile,
        cwd: Option<PathBuf>,
        settings: &Settings,
        window_id: u64,
    ) -> Result<(Self, async_channel::Receiver<Event>)> {
        crate::platform::trace_startup("session_start");
        let restore_cwd = cwd.filter(|path| path.is_dir());
        let cwd = restore_cwd
            .clone()
            .or_else(|| profile.cwd.clone())
            .unwrap_or_else(crate::platform::home_dir);
        if !cwd.is_dir() {
            anyhow::bail!(crate::tf!("starting_directory_not_found_arg0", arg0 => cwd.display()));
        }
        let (tx, rx) = async_channel::unbounded();
        let pending = Arc::new(AtomicBool::new(false));
        let proxy = EventProxy {
            tx,
            pending: pending.clone(),
        };
        let size = GridSize::default();
        let terminal = Arc::new(FairMutex::new(Term::new(
            term_config(settings),
            &size,
            proxy.clone(),
        )));
        let mut env: std::collections::HashMap<_, _> = profile.env.clone().into_iter().collect();
        if let Some(path) = restore_cwd {
            env.insert(
                "EDOLTERM_RESTORE_CWD".into(),
                path.to_string_lossy().into_owned(),
            );
        }
        let args = working_directory::shell_args(&profile, &mut env);
        env.entry("TERM".into())
            .or_insert_with(|| "xterm-256color".into());
        env.entry("COLORTERM".into())
            .or_insert_with(|| "truecolor".into());
        env.entry("TERM_PROGRAM".into())
            .or_insert_with(|| "edolterm".into());
        env.entry("TERM_PROGRAM_VERSION".into())
            .or_insert_with(|| env!("CARGO_PKG_VERSION").into());
        // Alacritty's Windows launcher concatenates the executable separately from args.
        // Quote executable paths containing spaces; escape_args handles each argument.
        #[cfg(windows)]
        let program = if profile.program.contains(' ') && !profile.program.starts_with('"') {
            format!("\"{}\"", profile.program)
        } else {
            profile.program.clone()
        };
        #[cfg(not(windows))]
        let program = profile.program.clone();
        let options = tty::Options {
            shell: Some(tty::Shell::new(program, args)),
            working_directory: Some(cwd.clone()),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        #[cfg(windows)]
        let pty = windows_pty::new(&options, size.into(), window_id, &profile.name);
        #[cfg(not(windows))]
        let pty = tty::new(&options, size.into(), window_id);
        let pty =
            pty.with_context(|| crate::tf!("failed_to_launch_arg0_arg1", arg0 => profile.name, arg1 => profile.program))?;
        crate::platform::trace_startup("pty_ready");
        Self::connect(pty, terminal, proxy, pending, size, cwd, rx)
    }

    #[cfg(windows)]
    pub fn attach(
        incoming: crate::handoff::Incoming,
        settings: &Settings,
    ) -> Result<(Self, async_channel::Receiver<Event>)> {
        let (tx, rx) = async_channel::unbounded();
        let pending = Arc::new(AtomicBool::new(false));
        let proxy = EventProxy {
            tx,
            pending: pending.clone(),
        };
        let size = GridSize::default();
        let terminal = Arc::new(FairMutex::new(Term::new(
            term_config(settings),
            &size,
            proxy.clone(),
        )));
        let mut pty = crate::handoff::Pty::new(incoming)?;
        use alacritty_terminal::event::OnResize;
        pty.on_resize(size.into());
        Self::connect(
            windows_pty::LevelTriggeredPty::wrap(pty),
            terminal,
            proxy,
            pending,
            size,
            crate::platform::home_dir(),
            rx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn connect<T: tty::EventedPty + alacritty_terminal::event::OnResize + Send + 'static>(
        pty: T,
        terminal: Arc<FairMutex<Terminal>>,
        proxy: EventProxy,
        pending: Arc<AtomicBool>,
        size: GridSize,
        cwd: PathBuf,
        rx: async_channel::Receiver<Event>,
    ) -> Result<(Self, async_channel::Receiver<Event>)> {
        let cwd = working_directory::WorkingDirectory::new(cwd);
        let pty = working_directory::TrackedPty::new(pty, cwd.clone());
        let event_loop = EventLoop::new(terminal.clone(), proxy, pty, true, false)?;
        let sender = event_loop.channel();
        let io_thread = event_loop.spawn();
        let (done_tx, completed) = async_channel::bounded(1);
        // Join and drop the PTY on a reaper thread: ClosePseudoConsole can block.
        std::thread::Builder::new()
            .name("edolterm-pty-reaper".into())
            .spawn(move || {
                drop(io_thread.join());
                let _ = done_tx.try_send(());
            })?;
        Ok((
            Self {
                terminal,
                cwd,
                size,
                sender,
                pending,
                completed,
            },
            rx,
        ))
    }

    pub fn write(&self, bytes: impl Into<Vec<u8>>) {
        let _ = self.sender.send(Msg::Input(bytes.into().into()));
    }

    pub fn working_directory(&self) -> PathBuf {
        self.cwd.get()
    }

    pub fn prompt_reported(&self) -> bool {
        self.cwd.reported()
    }

    pub fn win32_input_mode(&self) -> bool {
        self.terminal.lock().mode().contains(TermMode::WIN32_INPUT)
    }

    pub fn input(&self, bytes: impl Into<Vec<u8>>) {
        {
            let mut terminal = self.terminal.lock();
            terminal.selection = None;
            terminal.scroll_display(Scroll::Bottom);
        }
        self.write(bytes);
    }

    pub fn resize(&mut self, size: GridSize) {
        if self.size == size {
            return;
        }
        self.terminal.lock().resize(size);
        let _ = self.sender.send(Msg::Resize(size.into()));
        self.size = size;
    }

    pub fn shutdown(&self) {
        let _ = self.sender.send(Msg::Shutdown);
    }

    pub fn plain_text(&self) -> String {
        let term = self.terminal.lock();
        term.bounds_to_string(
            Point::new(Line(-(term.history_size() as i32)), Column(0)),
            Point::new(
                Line(term.screen_lines() as i32 - 1),
                Column(term.columns() - 1),
            ),
        )
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn osc52_writes_follow_settings_and_reads_stay_blocked() {
        use alacritty_terminal::vte::ansi::Processor;

        let (tx, rx) = async_channel::unbounded();
        let proxy = EventProxy {
            tx,
            pending: Arc::new(AtomicBool::new(false)),
        };
        let mut settings = Settings::default();
        let mut terminal = Term::new(term_config(&settings), &GridSize::default(), proxy);
        let mut parser: Processor = Processor::new();
        let mut check = |terminal: &mut Terminal, expected: Option<&str>| {
            parser.advance(terminal, b"\x1b]52;c;Q09QWV9NRQ==\x07\x1b]52;c;?\x07");
            let mut copied = None;
            while let Ok(event) = rx.try_recv() {
                match event {
                    Event::ClipboardStore(_, text) => copied = Some(text),
                    Event::ClipboardLoad(..) => panic!("unexpected OSC 52 clipboard read"),
                    _ => {}
                }
            }
            assert_eq!(copied.as_deref(), expected);
        };
        check(&mut terminal, Some("COPY_ME"));
        settings.allow_osc52 = false;
        terminal.set_options(term_config(&settings));
        check(&mut terminal, None);
        settings.allow_osc52 = true;
        terminal.set_options(term_config(&settings));
        check(&mut terminal, Some("COPY_ME"));
    }

    #[test]
    fn reports_win32_input_mode_from_the_terminal_state() {
        use alacritty_terminal::vte::ansi::Processor;

        let (tx, rx) = async_channel::unbounded();
        let proxy = EventProxy {
            tx,
            pending: Arc::new(AtomicBool::new(false)),
        };
        let mut terminal = Term::new(
            term_config(&Settings::default()),
            &GridSize::default(),
            proxy,
        );
        let mut parser: Processor = Processor::new();
        let report = |expected: &[&str]| {
            let replies: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|event| match event {
                    Event::PtyWrite(reply) => Some(reply),
                    _ => None,
                })
                .collect();
            assert_eq!(replies, expected);
        };

        parser.advance(&mut terminal, b"\x1b[?9001$p");
        report(&["\x1b[?9001;2$y"]);

        parser.advance(
            &mut terminal,
            b"\x1b[?9001:1h\x1b[?1:1;9001h\x1b[?1;9001:1h",
        );
        assert!(
            !terminal
                .mode()
                .intersects(TermMode::WIN32_INPUT | TermMode::APP_CURSOR)
        );
        parser.advance(&mut terminal, b"\x1b[?9001:1$p\x1b[?9001;1:1$p");
        report(&[]);

        for byte in b"\x1b[?1;9001h" {
            parser.advance(&mut terminal, &[*byte]);
        }
        assert!(terminal.mode().contains(TermMode::WIN32_INPUT));
        parser.advance(&mut terminal, b"\x1b[?2004h\x1b[?2004$p\x1b[?9001$p");
        report(&["\x1b[?2004;1$y", "\x1b[?9001;1$y"]);

        parser.advance(&mut terminal, b"\x1b[?2004:1;9001l\x1b[?9001:1;2004l");
        assert!(
            terminal
                .mode()
                .contains(TermMode::WIN32_INPUT | TermMode::BRACKETED_PASTE)
        );

        parser.advance(&mut terminal, b"\x1b[?9001l\x1b[?9001$p");
        assert!(!terminal.mode().contains(TermMode::WIN32_INPUT));
        report(&["\x1b[?9001;2$y"]);

        parser.advance(&mut terminal, b"\x1b[?9001h\x1bc\x1b[?9001$p");
        assert!(!terminal.mode().contains(TermMode::WIN32_INPUT));
        report(&["\x1b[?9001;2$y"]);

        parser.advance(&mut terminal, b"\x1b[?9002$p");
        report(&["\x1b[?9002;0$y"]);
    }

    #[test]
    fn synchronized_output_commits_frames_separately_from_input_modes() {
        use alacritty_terminal::vte::ansi::Processor;

        let (tx, rx) = async_channel::unbounded();
        let proxy = EventProxy {
            tx,
            pending: Arc::new(AtomicBool::new(false)),
        };
        let mut terminal = Term::new(
            term_config(&Settings::default()),
            &GridSize::default(),
            proxy,
        );
        let mut parser: Processor = Processor::new_with_unbuffered_sync();
        let replies = || {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|event| match event {
                    Event::PtyWrite(reply) => Some(reply),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        // The previously visible frame may arrive in the same read as the start of the update.
        parser.advance(&mut terminal, b"old\x1b[?20");
        parser.advance(
            &mut terminal,
            b"26h\rnew\x1b[?9001h\x1b[?2004h\x1b[?2004$p\x1b[?9001$p\x1b[?2026$p",
        );
        let held = terminal.render_snapshot();
        assert_eq!(held.cells[0].1.c, 'o');
        assert_eq!(
            terminal
                .renderable_content()
                .display_iter
                .next()
                .unwrap()
                .cell
                .c,
            'n'
        );
        assert!(
            terminal
                .mode()
                .contains(TermMode::WIN32_INPUT | TermMode::BRACKETED_PASTE)
        );
        assert_eq!(
            replies(),
            ["\x1b[?2004;1$y", "\x1b[?9001;1$y", "\x1b[?2026;1$y"]
        );

        terminal.resize(GridSize {
            cols: 80,
            ..GridSize::default()
        });
        let deadline = parser.sync_timeout().sync_timeout().unwrap();
        parser.advance(&mut terminal, b"\x1b[?2026h\x1b[?9001l\x1b[?9001$p");
        assert_eq!(parser.sync_timeout().sync_timeout(), Some(deadline));
        assert!(Arc::ptr_eq(&held, &terminal.render_snapshot()));
        assert!(!terminal.mode().contains(TermMode::WIN32_INPUT));
        assert_eq!(replies(), ["\x1b[?9001;2$y"]);

        // Ending one update and starting the next in the same read publishes the intervening frame.
        parser.advance(&mut terminal, b"\x1b[?2026l\x1b[?2026h\rlast");
        assert_eq!(terminal.render_snapshot().cells[0].1.c, 'n');
        assert!(parser.sync_timeout().sync_timeout().is_some());
        parser.stop_sync(&mut terminal);
        assert_eq!(terminal.render_snapshot().cells[0].1.c, 'l');
        assert_eq!(parser.sync_timeout().sync_timeout(), None);

        parser.advance(
            &mut terminal,
            b"\x1b[?2026h\x1b[?9001h\x1bc\x1b[?2026$p\x1b[?9001$p",
        );
        assert!(terminal.synchronized_snapshot().is_none());
        assert_eq!(parser.sync_timeout().sync_timeout(), None);
        assert_eq!(replies(), ["\x1b[?2026;2$y", "\x1b[?9001;2$y"]);

        parser.advance(&mut terminal, b"A\x1b[?2026h\rB\x1b[?2026l");
        assert_eq!(terminal.render_snapshot().cells[0].1.c, 'B');
        assert_eq!(parser.sync_timeout().sync_timeout(), None);
    }

    #[test]
    #[cfg(windows)]
    fn profile_name_is_the_initial_console_title_and_shell_title_changes_are_delivered() {
        let mut programs = vec![PathBuf::from("powershell.exe")];
        if let Some(pwsh) = crate::platform::find_program("pwsh") {
            programs.push(pwsh);
        }
        // This value appears only in lpTitle, never in the child command. It
        // exercises UTF-16, quotes and spaces through the real console API.
        let initial_title = "셸 '프로필' \"🙂\"";
        let changed_title = r"작업: C:\custom\pwsh.exe";
        let script = r#"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); Start-Sleep -Milliseconds 300; [Console]::WriteLine(('INITIAL_' + [Console]::Title + '_END')); [Console]::Title = '작업: C:\custom\pwsh.exe'; Start-Sleep -Seconds 20"#;
        for program in programs {
            let profile = Profile::new(
                "initial-title",
                initial_title,
                program.to_string_lossy(),
                &["-NoLogo", "-NoProfile", "-Command", script],
            );
            let (session, events) = Session::start(profile, None, &Settings::default(), 0).unwrap();
            let started = Instant::now();
            let mut changed = false;
            loop {
                while let Ok(event) = events.try_recv() {
                    match event {
                        Event::PtyWrite(text) => session.write(text.into_bytes()),
                        Event::Wakeup => session.pending.store(false, Ordering::Release),
                        Event::Title(title) if title == changed_title => changed = true,
                        _ => {}
                    }
                }
                // An elevated PowerShell may prepend its localized prefix; the
                // initial title must still be the supplied name, not its path.
                let output = session.plain_text();
                if output.contains(&format!("{initial_title}_END")) && changed {
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(20),
                    "program: {program:?}, output: {output}, title changed: {changed}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            stop_and_wait(&session);
        }
    }

    #[test]
    #[cfg(windows)]
    fn changed_shell_directories_survive_session_save_and_restart() {
        use crate::config::{SavedSession, SavedTab};
        let root = std::env::temp_dir().join(format!("edolterm-cwd-{}", std::process::id()));
        let mut profiles = vec![
            Profile::new(
                "powershell",
                "Windows PowerShell",
                "powershell.exe",
                &["-NoLogo", "-NoProfile"],
            ),
            Profile::new("cmd", "CMD", "cmd.exe", &["/D"]),
        ];
        if let Some(pwsh) = crate::platform::find_program("pwsh") {
            profiles.push(Profile::new(
                "pwsh",
                "PowerShell",
                pwsh.to_string_lossy(),
                &["-NoLogo", "-NoProfile"],
            ));
        }
        let mut saved = SavedSession::default();
        for profile in &profiles {
            let dir = root.join(format!("{} 한글 '프로젝트; 경로", profile.id));
            std::fs::create_dir_all(&dir).unwrap();
            // Windows can expose TEMP through an 8.3 alias while the shell
            // reports its long path. Compare resolved filesystem paths.
            let expected_directory = dir.canonicalize().unwrap();
            let (session, events) =
                Session::start(profile.clone(), None, &Settings::default(), 0).unwrap();
            let command = if profile.id == "cmd" {
                format!("cd /d \"{}\"\r", dir.display())
            } else {
                format!(
                    "Set-Location -LiteralPath '{}'\r",
                    dir.to_string_lossy().replace('\'', "''")
                )
            };
            session.input(command.into_bytes());
            pump_until(&session, &events, || {
                session
                    .working_directory()
                    .canonicalize()
                    .is_ok_and(|actual| actual == expected_directory)
            });
            saved.tabs.push(SavedTab {
                profile_id: profile.id.clone(),
                cwd: session.working_directory(),
                custom_title: None,
                color: None,
            });
            stop_and_wait(&session);
        }
        saved.save(&root).unwrap();
        let saved = SavedSession::load(&root).unwrap();
        assert_eq!(saved.tabs.len(), profiles.len());
        for (tab, profile) in saved.tabs.into_iter().zip(profiles) {
            let (mut session, events) = Session::start(
                profile.clone(),
                Some(tab.cwd.clone()),
                &Settings::default(),
                0,
            )
            .unwrap();
            // Read the actual restarted shell location, not just Session metadata.
            let command = if profile.id == "cmd" {
                "echo RESTORED_%CD%\r"
            } else {
                "[Console]::WriteLine(('RESTORED_' + $PWD.ProviderPath))\r"
            };
            session.resize(GridSize {
                cols: 300,
                ..GridSize::default()
            });
            session.input(command.as_bytes().to_vec());
            let expected = format!("RESTORED_{}", tab.cwd.display());
            pump_until(&session, &events, || {
                session.plain_text().contains(&expected)
            });
            stop_and_wait(&session);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn powershell_integration_preserves_custom_prompt_and_command_status() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut programs = vec![PathBuf::from("powershell.exe")];
        if let Some(pwsh) = crate::platform::find_program("pwsh") {
            programs.push(pwsh);
        }
        for program in programs {
            let script = format!(
                "function global:prompt {{ \"PROMPT_STATUS:$?,$global:LASTEXITCODE,$($global:Error.Count)> \" }}\n{}",
                include_str!("../assets/shell-integration/powershell.ps1")
            );
            let encoded = STANDARD.encode(
                script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let profile = Profile::new(
                "prompt",
                "Prompt",
                program.to_string_lossy(),
                &[
                    "-NoLogo",
                    "-NoProfile",
                    "-NoExit",
                    "-EncodedCommand",
                    &encoded,
                ],
            );
            let (session, events) = Session::start(profile, None, &Settings::default(), 0).unwrap();
            session.input(b"cmd.exe /d /c exit 7\r".to_vec());
            pump_until(&session, &events, || {
                session.plain_text().contains("PROMPT_STATUS:False,7,0>")
            });
            session.input(b"$null = 1\r".to_vec());
            pump_until(&session, &events, || {
                session.plain_text().contains("PROMPT_STATUS:True,7,0>")
            });
            stop_and_wait(&session);
        }
    }

    #[cfg(windows)]
    fn pump_until(
        session: &Session,
        events: &async_channel::Receiver<Event>,
        ready: impl Fn() -> bool,
    ) {
        let start = Instant::now();
        loop {
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::PtyWrite(text) => session.write(text.into_bytes()),
                    Event::Wakeup => session.pending.store(false, Ordering::Release),
                    _ => {}
                }
            }
            if ready() {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "cwd: {:?}, PTY output: {}",
                session.working_directory(),
                session.plain_text()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(windows)]
    fn stop_and_wait(session: &Session) {
        session.shutdown();
        let start = Instant::now();
        while session.completed.try_recv().is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "ConPTY did not close"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    #[cfg(windows)]
    fn conpty_preserves_background_colors_and_color_environment() {
        use alacritty_terminal::vte::ansi::{Color, Rgb};
        let script = r#"$e = [char]27; [Console]::Write("${e}[0m${e}[2J${e}[H${e}[48;2;38;38;38mT  ${e}[0m`r`n${e}[48;5;236mI  ${e}[0m`r`n${e}[100mN  ${e}[0m`r`n${e}]10;?${e}\${e}]11;?${e}\"); Start-Sleep -Milliseconds 300; $reply = ''; while ([Console]::KeyAvailable) { $reply += [Console]::ReadKey($true).KeyChar }; [Console]::Write("REPLY:$([Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($reply)))`r`nENV:$env:TERM,$env:COLORTERM,$env:TERM_PROGRAM`r`n"); Start-Sleep -Seconds 20"#;
        let profile = Profile::new(
            "colors",
            "colors",
            "powershell.exe",
            &["-NoLogo", "-NoProfile", "-Command", script],
        );
        let (session, events) = Session::start(profile, None, &Settings::default(), 0).unwrap();
        let started = Instant::now();
        let mut color_requests = Vec::new();
        loop {
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::PtyWrite(text) => session.write(text.into_bytes()),
                    Event::Wakeup => session.pending.store(false, Ordering::Release),
                    Event::ColorRequest(i, f) => {
                        color_requests.push(i);
                        let color = crate::theme::TerminalTheme::default()
                            .rgb(i, session.terminal.lock().renderable_content().colors);
                        session.write(f(color).into_bytes());
                    }
                    _ => {}
                }
            }
            let text = session.plain_text();
            if text.contains("ENV:") {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "PTY output: {text}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            session
                .plain_text()
                .contains("ENV:xterm-256color,truecolor,edolterm")
        );
        // System ConPTY versions may swallow OSC queries. Report this separately
        // from SGR preservation; lack of OSC support is not a cell color failure.
        eprintln!("OSC color queries received by terminal: {color_requests:?}");
        if let Some(reply) = session
            .plain_text()
            .lines()
            .find(|line| line.starts_with("REPLY:"))
        {
            eprintln!("OSC reply (base64): {}", &reply[6..]);
        }
        let term = session.terminal.lock();
        for (row, marker, gray) in [(0, 'T', 38), (1, 'I', 48), (2, 'N', 118)] {
            let expected = Rgb {
                r: gray,
                g: gray,
                b: gray,
            };
            assert_eq!(term.grid()[Point::new(Line(row), Column(0))].c, marker);
            for col in 0..3 {
                let cell = &term.grid()[Point::new(Line(row), Column(col))];
                let actual = match cell.bg {
                    Color::Spec(rgb) => rgb,
                    Color::Indexed(i) => crate::theme::TerminalTheme::default()
                        .rgb(i as usize, term.renderable_content().colors),
                    Color::Named(i) => crate::theme::TerminalTheme::default()
                        .rgb(i as usize, term.renderable_content().colors),
                };
                assert_eq!(actual, expected, "background for {marker} column {col}");
            }
        }
        drop(term);
        session.shutdown();
    }

    #[test]
    #[cfg(windows)]
    fn powershell_uses_utf8_after_legacy_console_encoding() {
        use base64::{Engine, engine::general_purpose::STANDARD};
        let mut programs = vec![PathBuf::from("powershell.exe")];
        if let Some(pwsh) = crate::platform::find_program("pwsh") {
            programs.push(pwsh);
        }
        for program in programs {
            let script = format!(
                "[Console]::InputEncoding = [Text.Encoding]::GetEncoding(437)\n\
                 [Console]::OutputEncoding = [Text.Encoding]::GetEncoding(437)\n\
                 $global:OutputEncoding = [Text.Encoding]::ASCII\n{}",
                include_str!("../assets/shell-integration/powershell.ps1")
            );
            let encoded = STANDARD.encode(
                script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            );
            let profile = Profile::new(
                "utf8",
                "UTF-8",
                program.to_string_lossy(),
                &[
                    "-NoLogo",
                    "-NoProfile",
                    "-NoExit",
                    "-EncodedCommand",
                    &encoded,
                ],
            );
            let (session, events) = Session::start(profile, None, &Settings::default(), 0).unwrap();
            session.input(b"[Console]::WriteLine(('UTF8_' + [char]0xD55C + [char]0xAE00 + '_OK')); [Console]::WriteLine(('ENCODINGS_' + [Console]::InputEncoding.CodePage + ',' + [Console]::OutputEncoding.CodePage + ',' + $OutputEncoding.CodePage))\r".to_vec());
            pump_until(&session, &events, || {
                let output = session.plain_text();
                output.contains("UTF8_한글_OK") && output.contains("ENCODINGS_65001,65001,65001")
            });
            stop_and_wait(&session);
        }
    }

    #[test]
    #[cfg(windows)]
    fn conpty_unicode_input_resize_and_shutdown() {
        let profile = Profile::new("test", "test", "powershell.exe", &["-NoLogo", "-NoProfile"]);
        let (mut session, events) = Session::start(profile, None, &Settings::default(), 0).unwrap();
        session.resize(GridSize {
            cols: 73,
            rows: 19,
            ..GridSize::default()
        });
        session.input("[Console]::WriteLine(('PTY_' + [char]0xD55C + [char]0xAE00 + '_OK')); $host.UI.RawUI.WindowSize.Width\r".as_bytes().to_vec());
        let start = Instant::now();
        loop {
            while let Ok(event) = events.try_recv() {
                match event {
                    Event::PtyWrite(text) => session.write(text.into_bytes()),
                    Event::Wakeup => session.pending.store(false, Ordering::Release),
                    _ => {}
                }
            }
            let text = session.plain_text();
            if text.contains("PTY_한글_OK") && text.lines().any(|l| l.trim() == "73") {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "PTY output: {text}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        session.shutdown();
        let start = Instant::now();
        while session.completed.try_recv().is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "ConPTY did not close"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
