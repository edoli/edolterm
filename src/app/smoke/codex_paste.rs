use super::*;
use alacritty_terminal::term::TermMode;
use anyhow::{Context as _, Result, ensure};

const LINES: [&str; 3] = ["edolterm paste one", "edolterm paste two", "edolterm paste three"];

pub(super) fn start(root: Entity<TerminalApp>, window: &mut Window, cx: &mut App) {
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let result = verify(root, handle, cx).await;
        let message = match result {
            Ok(()) => concat!(
                "PASS: Ctrl+Shift+V inserted all three lines and submitted zero requests. ",
                "Explicit Enter submitted one request containing all three lines."
            ).to_owned(),
            Err(error) => format!("FAIL: {error:#}"),
        };
        let path = std::env::var_os("EDOLTERM_PASTE_PROBE_RESULT").unwrap();
        std::fs::write(path, message).unwrap();
        let _ = cx.update(|cx| cx.quit());
    })
    .detach();
}

async fn verify(root: Entity<TerminalApp>, handle: AnyWindowHandle, cx: &mut AsyncApp) -> Result<()> {
    let codex = std::env::var("EDOLTERM_PASTE_PROBE_CODEX")?;
    let cwd = std::env::current_dir()?;
    let cwd = cwd.to_str().context("probe working directory is not UTF-8")?;
    let requests = PathBuf::from(std::env::var_os("EDOLTERM_PASTE_PROBE_REQUESTS").context("request log")?);
    let terminal = handle.update(cx, |_, window, cx| {
        root.update(cx, |app, cx| {
            let profile = Profile::new("paste-probe", "Codex", codex, &["--no-alt-screen", "--no-daemon", "--cd", cwd]);
            app.add_terminal(profile, None, window, cx);
            app.active_terminal().unwrap()
        })
    })?;
    let snapshot = |cx: &AsyncApp| {
        terminal.read_with(cx, |view, _| {
            view.session.as_ref().map_or_else(
                || (false, String::new()),
                |session| {
                    let bracketed = session.terminal.lock().mode().contains(TermMode::BRACKETED_PASTE);
                    (bracketed, session.plain_text())
                },
            )
        })
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (bracketed, text) = snapshot(cx);
        if bracketed && text.contains("OpenAI Codex") {
            break;
        }
        ensure!(Instant::now() < deadline, "waiting for the Codex editor: {text}");
        cx.background_executor().timer(Duration::from_millis(100)).await;
    }
    cx.background_executor().timer(Duration::from_millis(750)).await;
    handle.update(cx, |_, window, cx| -> Result<()> {
        terminal.read(cx).focus.clone().focus(window, cx);
        window.refresh();
        window.draw(cx).clear(cx);
        cx.write_to_clipboard(ClipboardItem::new_string(LINES.join("\r\n")));
        window.dispatch_keystroke(Keystroke::parse("ctrl-shift-v")?, cx);
        Ok(())
    })??;
    cx.background_executor().timer(Duration::from_millis(1_200)).await;
    ensure!(std::fs::read(&requests)?.is_empty(), "paste submitted a request without Enter");
    let (_, text) = snapshot(cx);
    ensure!(LINES.iter().all(|line| text.contains(line)), "incomplete pasted draft: {text}");
    ensure!(!text.contains("Unsent draft:"), "Codex did not keep the active draft: {text}");
    handle.update(cx, |_, window, cx| -> Result<()> {
        let enter = Keystroke::parse("enter")?;
        window.dispatch_keystroke(enter.clone(), cx);
        window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke: enter }), cx);
        Ok(())
    })??;
    let deadline = Instant::now() + Duration::from_secs(15);
    let expected = serde_json::to_string(&LINES.join("\n"))?;
    loop {
        let log = std::fs::read_to_string(&requests)?;
        if !log.is_empty() {
            ensure!(log.lines().count() == 1 && log.contains(&expected), "unexpected submit payload: {log}");
            return Ok(());
        }
        let (_, text) = snapshot(cx);
        ensure!(Instant::now() < deadline, "no request after explicit Enter: {text}");
        cx.background_executor().timer(Duration::from_millis(100)).await;
    }
}
