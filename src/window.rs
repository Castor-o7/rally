//! `rally view --window` (RAL-208): the viewer in a window of its own, without a browser.
//!
//! `rally view --window` makes sure the viewer runs, as `rally view` does, asks it for a one-time
//! code, and starts `rally view-window` on its own, giving it the code's address on its standard
//! input, never in its arguments, which other accounts can read in `/proc`. That process opens a
//! plain window holding a system webview (WebKitGTK on Linux, WKWebView on macOS): no address bar,
//! no tabs, no menus. It loads the code's page and presses its **Sign in** button, as a person would
//! in a browser, so the session is the viewer's ordinary one, made from the read-only pairing.
//!
//! The window keeps to the viewer: a link to anywhere else opens in the desktop's browser. Its size
//! and position are kept in `view-window.json` beside the pairing, written as they change and read
//! when it next opens, and the webview's cookies and cache in `view-window/` there.
//!
//! On a Wayland desktop a window can't learn or choose where it is, so the window runs through
//! XWayland (`GDK_BACKEND=x11`) when an X display is there, unless `GDK_BACKEND` is already set.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The window's class, for a window manager to match it by (RAL-211): on X11 and XWayland its
/// `WM_CLASS` is `local.rally.view`, `Local.rally.view`, which KWin gives as the resource class
/// `local.rally.view`. Like the macOS bundle's `local.rally.cli`, it names no person or place.
pub const WINDOW_CLASS: &str = "local.rally.view";

/// Where the window's size and position are kept, beside the pairing.
pub const STATE_FILE: &str = "view-window.json";
/// The webview's own data (its cookies and cache), beside the pairing.
pub const DATA_DIR: &str = "view-window";
/// The window process's output, beside the pairing.
pub const LOG_FILE: &str = "view-window.log";
/// Where an open window listens, so a second `rally view --window` steers it instead of opening
/// another: `view-window.sock` beside the pairing when there's no `XDG_RUNTIME_DIR`.
pub const SOCKET_FILE: &str = "view-window.sock";

/// Where the window for the pairing at `config` listens (RAL-211). Under the session's own
/// `runtime` directory (`$XDG_RUNTIME_DIR/rally/`, made 0700) when there is one, so another session,
/// such as a nested desktop with a runtime directory of its own, can't reach a window it didn't
/// open; named for the pairing, so two pairings' windows on one desktop stay apart. Without one,
/// `view-window.sock` beside the pairing, as before.
pub fn socket_for(config: &Path, runtime: Option<&Path>) -> PathBuf {
    use sha2::{Digest, Sha256};
    match runtime.filter(|dir| dir.is_absolute()) {
        Some(dir) => {
            let pairing = std::path::absolute(config).unwrap_or_else(|_| config.to_owned());
            let id = hex::encode(Sha256::digest(pairing.as_os_str().as_encoded_bytes()));
            dir.join("rally")
                .join(format!("view-window-{}.sock", &id[..16]))
        }
        None => config.with_file_name(SOCKET_FILE),
    }
}

/// Whether `route` is one the window may be sent to with `--at`: a viewer route such as
/// `inbox/5846`, `team/deft-pelican` or `story/YGG-43`, of letters, digits and `/._-` only, so it
/// can go into an address and a script as it is.
pub fn valid_route(route: &str) -> bool {
    !route.is_empty()
        && route.len() <= 200
        && !route.starts_with('/')
        && !route.contains("..")
        && route
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'))
}

/// The script that takes the window's page to `route`.
pub fn go_to(route: &str) -> String {
    debug_assert!(valid_route(route));
    format!("location.hash = \"#/{route}\";")
}

/// What `rally view --window` sends an open window: come forward, and go to the route if there is
/// one.
pub fn message(route: Option<&str>) -> String {
    match route {
        Some(route) => format!("show {route}\n"),
        None => "show\n".to_owned(),
    }
}

/// What a message asks: `Some(route)` to come forward (and go to the route), `None` if it's not a
/// message the window takes.
pub fn read_message(line: &str) -> Option<Option<String>> {
    let line = line.trim_end_matches('\n');
    if line == "show" {
        return Some(None);
    }
    let route = line.strip_prefix("show ")?;
    valid_route(route).then(|| Some(route.to_owned()))
}

/// Hands `route` to a window that's already open, if one answers at `socket`. Returns whether one did.
pub fn steer(socket: &Path, route: Option<&str>) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(socket) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(3)));
    if stream.write_all(message(route).as_bytes()).is_err() {
        return false;
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut reply = String::new();
    stream.read_to_string(&mut reply).is_ok() && reply.trim() == "ok"
}

/// The window's size and position, in logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Geometry {
    pub width: f64,
    pub height: f64,
    /// Where its top-left corner was, when the desktop said.
    #[serde(default)]
    pub x: Option<f64>,
    #[serde(default)]
    pub y: Option<f64>,
}

impl Default for Geometry {
    fn default() -> Self {
        Geometry {
            width: 1280.0,
            height: 820.0,
            x: None,
            y: None,
        }
    }
}

/// The smallest a window opens at, so a bad file can't open it as a speck.
pub const MIN_WIDTH: f64 = 360.0;
pub const MIN_HEIGHT: f64 = 240.0;

impl Geometry {
    /// The kept geometry at `path`, made sane: missing or unreadable is the default, and a size
    /// below the minimum or not a number is raised to it.
    pub fn load(path: &Path) -> Geometry {
        let kept: Option<Geometry> = crate::view::read_json(path).ok().flatten();
        let mut g = kept.unwrap_or_default();
        let size = |v: f64, min: f64| if v.is_finite() { v.max(min) } else { min };
        g.width = size(g.width, MIN_WIDTH);
        g.height = size(g.height, MIN_HEIGHT);
        let place = |v: Option<f64>| v.filter(|v| v.is_finite());
        g.x = place(g.x);
        g.y = place(g.y);
        g
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        crate::view::write_json(path, self)
    }
}

/// The scheme, host and port of an `http` address: what the window keeps to.
pub fn origin(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("http://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(&url[.."http://".len() + end])
}

/// Whether the window may go to `url` itself: the viewer's own pages and nothing else. Anything
/// else (another site, a file, a `javascript:` address) goes to the desktop's browser if it's web,
/// and nowhere if it isn't.
pub fn stays_in_window(viewer: &str, url: &str) -> bool {
    url == "about:blank" || (origin(url).is_some() && origin(url) == origin(viewer))
}

/// Whether `url` is the viewer's sign-in page, with a code's 64 hex digits: the page whose button
/// the window presses.
pub fn is_sign_in(viewer: &str, url: &str) -> bool {
    if !stays_in_window(viewer, url) {
        return false;
    }
    let Some((_, query)) = url.split_once('?') else {
        return false;
    };
    query.split('&').any(|pair| {
        pair.strip_prefix("code=")
            .is_some_and(|c| c.len() == 64 && c.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

/// The script that presses the sign-in page's one button. It runs from the window, not the page,
/// whose security policy allows no script of its own.
pub const PRESS_SIGN_IN: &str = "(function(){var f=document.querySelector('form');if(f){f.requestSubmit?f.requestSubmit():f.submit();}})();";

/// The files the window keeps, beside the pairing at `config`.
pub struct Files {
    pub state: PathBuf,
    pub data: PathBuf,
    pub log: PathBuf,
    pub socket: PathBuf,
}

impl Files {
    pub fn beside(config: &Path) -> Files {
        Files {
            state: config.with_file_name(STATE_FILE),
            data: config.with_file_name(DATA_DIR),
            log: config.with_file_name(LOG_FILE),
            socket: socket_for(
                config,
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .as_deref(),
            ),
        }
    }
}

/// Starts `exe view-window` on its own, outliving this command, handing it `url`, and the route to
/// go to once signed in if there is one, on its standard input. Its output goes to the log.
/// Returns its process id.
pub fn start(
    exe: &Path,
    global: &[String],
    url: &str,
    route: Option<&str>,
    files: &Files,
) -> Result<u32, String> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    if let Some(parent) = files.log.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("can't make {}: {e}", parent.display()))?;
    }
    let out = std::fs::File::create(&files.log)
        .map_err(|e| format!("can't write {}: {e}", files.log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let mut command = std::process::Command::new(exe);
    command
        .args(global)
        .arg("view-window")
        .stdin(std::process::Stdio::piped())
        .stdout(out)
        .stderr(err)
        // Its own process group, so closing this terminal doesn't close the window.
        .process_group(0);
    if cfg!(target_os = "linux") {
        for (name, value) in linux_env(|name| std::env::var_os(name).is_some()) {
            command.env(name, value);
        }
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("can't start {}: {e}", exe.display()))?;
    let mut stdin = child.stdin.take().ok_or("the window has no input")?;
    stdin
        .write_all(format!("{url}\n{}\n", route.unwrap_or("")).as_bytes())
        .map_err(|e| format!("can't hand the window its address: {e}"))?;
    drop(stdin);
    // A window that can't open (no display, no webview) ends at once: say so, from its log.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    if let Ok(Some(status)) = child.try_wait() {
        // Its last line says why: one line, as a caller showing the reason wants it.
        let log = std::fs::read_to_string(&files.log).unwrap_or_default();
        let why = log
            .lines()
            .rev()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(
                || format!("nothing in {}", files.log.display()),
                str::to_owned,
            );
        return Err(format!("the window closed at once ({status}): {why}"));
    }
    Ok(child.id())
}

/// What the window process is given on Linux, by which variables are `set`, each only if it isn't
/// set already: XWayland on a Wayland desktop with an X display, so it can keep its position; and
/// WebKitGTK's renderer without DMA-BUF, which on some drivers (NVIDIA's, and a headless display)
/// can't make its buffers ("Failed to create GBM buffer") and shows an empty window.
pub fn linux_env(set: impl Fn(&str) -> bool) -> Vec<(&'static str, &'static str)> {
    let mut env = Vec::new();
    if !set("GDK_BACKEND") && set("WAYLAND_DISPLAY") && set("DISPLAY") {
        env.push(("GDK_BACKEND", "x11"));
    }
    if !set("WEBKIT_DISABLE_DMABUF_RENDERER") {
        env.push(("WEBKIT_DISABLE_DMABUF_RENDERER", "1"));
    }
    env
}

/// `rally view-window`: reads the address from standard input and opens the window. Returns when
/// it's closed.
#[cfg(feature = "window")]
pub fn run(files: &Files) -> Result<(), String> {
    use std::io::Read;
    let mut input = String::new();
    std::io::stdin()
        .take(4096)
        .read_to_string(&mut input)
        .map_err(|e| format!("can't read the address: {e}"))?;
    let mut lines = input.lines();
    let url = lines.next().unwrap_or("").trim().to_owned();
    if origin(&url).is_none() {
        return Err("the window was given no viewer address on its input".into());
    }
    let route = lines.next().map(str::trim).filter(|r| !r.is_empty());
    if let Some(route) = route
        && !valid_route(route)
    {
        return Err(format!("not a viewer route: {route:?}"));
    }
    gui::run(&url, route.map(str::to_owned), files)
}

#[cfg(not(feature = "window"))]
pub fn run(_files: &Files) -> Result<(), String> {
    Err("this rally was built without its window (the `window` feature)".into())
}

#[cfg(feature = "window")]
mod gui {
    use super::*;
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    use tao::dpi::{LogicalPosition, LogicalSize};
    use tao::event::{Event, StartCause, WindowEvent};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};
    use tao::window::WindowBuilder;
    use wry::{NewWindowResponse, PageLoadEvent, WebContext, WebViewBuilder};

    enum Ask {
        PressSignIn,
        /// The viewer's own page has loaded, signed in.
        Loaded,
        /// Another `rally view --window`: come forward, and go to the route if there is one.
        Show(Option<String>),
    }

    /// How long after the last move or resize the geometry is written.
    const SETTLE: Duration = Duration::from_millis(400);

    /// Listens at the socket for another `rally view --window`, and hands what it asks to the window.
    /// A socket left by a window that's gone is replaced; one that answers means a window is open.
    fn listen(socket: &Path, proxy: tao::event_loop::EventLoopProxy<Ask>) -> Result<(), String> {
        use std::io::{Read, Write};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::{UnixListener, UnixStream};
        if UnixStream::connect(socket).is_ok() {
            return Err("a viewer window is already open".into());
        }
        if let Some(dir) = socket.parent()
            && dir.file_name().is_some_and(|name| name == "rally")
            && !dir.exists()
        {
            // Our own directory under the runtime one: only this account may use it.
            std::fs::create_dir_all(dir)
                .and_then(|()| {
                    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                })
                .map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        }
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket)
            .map_err(|e| format!("can't listen at {}: {e}", socket.display()))?;
        let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                let _ = (&mut stream).take(256).read_to_string(&mut line);
                let reply = match read_message(&line) {
                    Some(route) => {
                        if proxy.send_event(Ask::Show(route)).is_err() {
                            return;
                        }
                        "ok\n"
                    }
                    None => "no\n",
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        Ok(())
    }

    pub fn run(url: &str, route: Option<String>, files: &Files) -> Result<(), String> {
        let geometry = Geometry::load(&files.state);
        // GTK takes the window's class from the program's name, which is otherwise `rally`, as for
        // every other rally command.
        #[cfg(target_os = "linux")]
        glib::set_prgname(Some(WINDOW_CLASS));
        // tao panics when there's no desktop to open on (no display, or GTK can't start), so that's
        // caught and said in one line, without the panic's own message.
        let quiet = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let made = std::panic::catch_unwind(|| EventLoopBuilder::<Ask>::with_user_event().build());
        std::panic::set_hook(quiet);
        let event_loop = made.map_err(|_| {
            "can't open a window: no desktop to open it on (is DISPLAY or WAYLAND_DISPLAY set?)"
                .to_owned()
        })?;
        let mut builder = WindowBuilder::new()
            .with_title("Rally")
            .with_inner_size(LogicalSize::new(geometry.width, geometry.height))
            .with_min_inner_size(LogicalSize::new(MIN_WIDTH, MIN_HEIGHT));
        if let (Some(x), Some(y)) = (geometry.x, geometry.y) {
            builder = builder.with_position(LogicalPosition::new(x, y));
        }
        let window = builder
            .build(&event_loop)
            .map_err(|e| format!("can't open a window: {e}"))?;

        std::fs::create_dir_all(&files.data)
            .map_err(|e| format!("can't make {}: {e}", files.data.display()))?;
        let mut context = WebContext::new(Some(files.data.clone()));
        let proxy = event_loop.create_proxy();
        listen(&files.socket, event_loop.create_proxy())?;
        let socket = files.socket.clone();
        let mut pending = route;
        let viewer = url.to_owned();
        let on_load = viewer.clone();
        let pressed = Cell::new(false);
        let to_browser = |url: &str| {
            if url.starts_with("http://") || url.starts_with("https://") {
                let _ = crate::view::open(url, None);
            }
        };
        let keep = viewer.clone();
        let new_window = viewer.clone();
        let builder = WebViewBuilder::new_with_web_context(&mut context)
            .with_url(url)
            .with_navigation_handler(move |to| {
                let stays = stays_in_window(&keep, &to);
                if !stays {
                    to_browser(&to);
                }
                stays
            })
            .with_new_window_req_handler(move |to, _| {
                if stays_in_window(&new_window, &to) {
                    // The viewer's own page asked for a new window: there's only this one.
                    NewWindowResponse::Deny
                } else {
                    to_browser(&to);
                    NewWindowResponse::Deny
                }
            })
            .with_on_page_load_handler(move |event, at| {
                if !matches!(event, PageLoadEvent::Finished) {
                    return;
                }
                // Press Sign in once, on the code's page; a second load of it would only be
                // refused, the code being spent.
                if is_sign_in(&on_load, &at) {
                    if !pressed.replace(true) {
                        let _ = proxy.send_event(Ask::PressSignIn);
                    }
                } else if stays_in_window(&on_load, &at) {
                    let _ = proxy.send_event(Ask::Loaded);
                }
            });

        #[cfg(target_os = "linux")]
        let webview = {
            use tao::platform::unix::WindowExtUnix;
            use wry::WebViewBuilderExtUnix;
            let vbox = window
                .default_vbox()
                .ok_or("the window has no box to hold a page")?;
            builder.build_gtk(vbox)
        };
        #[cfg(not(target_os = "linux"))]
        let webview = builder.build(&window);
        let webview = webview.map_err(|e| format!("can't make the webview: {e}"))?;
        println!(
            "rally view-window: opened {}",
            origin(&viewer).unwrap_or("")
        );

        let state = files.state.clone();
        let mut kept = geometry;
        let mut due: Option<Instant> = None;
        event_loop.run(move |event, _, flow| {
            *flow = match due {
                Some(at) => ControlFlow::WaitUntil(at),
                None => ControlFlow::Wait,
            };
            let scale = window.scale_factor();
            let note = |kept: &mut Geometry| {
                let size: LogicalSize<f64> = window.inner_size().to_logical(scale);
                kept.width = size.width;
                kept.height = size.height;
                if let Ok(at) = window.outer_position() {
                    let at: LogicalPosition<f64> = at.to_logical(scale);
                    kept.x = Some(at.x);
                    kept.y = Some(at.y);
                }
            };
            match event {
                Event::UserEvent(Ask::PressSignIn) => {
                    if let Err(e) = webview.evaluate_script(PRESS_SIGN_IN) {
                        eprintln!("rally view-window: can't press Sign in: {e}");
                    }
                }
                Event::UserEvent(Ask::Loaded) => {
                    if let Some(route) = pending.take()
                        && let Err(e) = webview.evaluate_script(&go_to(&route))
                    {
                        eprintln!("rally view-window: can't go to {route}: {e}");
                    }
                }
                Event::UserEvent(Ask::Show(route)) => {
                    window.set_minimized(false);
                    window.set_visible(true);
                    window.set_focus();
                    if let Some(route) = route
                        && let Err(e) = webview.evaluate_script(&go_to(&route))
                    {
                        eprintln!("rally view-window: can't go to {route}: {e}");
                    }
                }
                Event::WindowEvent {
                    event: WindowEvent::Moved(_) | WindowEvent::Resized(_),
                    ..
                } => {
                    note(&mut kept);
                    let at = Instant::now() + SETTLE;
                    due = Some(at);
                    *flow = ControlFlow::WaitUntil(at);
                }
                Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                    due = None;
                    if let Err(e) = kept.save(&state) {
                        eprintln!("rally view-window: {e}");
                    }
                    *flow = ControlFlow::Wait;
                }
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                } => {
                    note(&mut kept);
                    if let Err(e) = kept.save(&state) {
                        eprintln!("rally view-window: {e}");
                    }
                    let _ = std::fs::remove_file(&socket);
                    *flow = ControlFlow::Exit;
                }
                _ => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEWER: &str = "http://127.0.0.1:7300/?code=x";

    #[test]
    fn the_window_keeps_to_the_viewer() {
        assert_eq!(
            origin("http://127.0.0.1:7300/a?b"),
            Some("http://127.0.0.1:7300")
        );
        assert_eq!(
            origin("http://127.0.0.1:7300"),
            Some("http://127.0.0.1:7300")
        );
        assert_eq!(origin("https://127.0.0.1:7300/"), None);
        assert_eq!(origin("http:///x"), None);
        assert!(stays_in_window(VIEWER, "http://127.0.0.1:7300/"));
        assert!(stays_in_window(
            VIEWER,
            "http://127.0.0.1:7300/story/RAL-1#x"
        ));
        assert!(stays_in_window(VIEWER, "about:blank"));
        assert!(!stays_in_window(VIEWER, "http://127.0.0.1:7301/"));
        assert!(!stays_in_window(VIEWER, "http://127.0.0.1:7300.evil/"));
        assert!(!stays_in_window(VIEWER, "http://127.0.0.1:73000/"));
        assert!(!stays_in_window(
            VIEWER,
            "https://github.com/Castor-o7/rally"
        ));
        assert!(!stays_in_window(VIEWER, "file:///etc/passwd"));
        assert!(!stays_in_window(VIEWER, "javascript:alert(1)"));
    }

    #[test]
    fn only_the_codes_page_is_pressed() {
        let code = "a1".repeat(32);
        assert!(is_sign_in(
            VIEWER,
            &format!("http://127.0.0.1:7300/?code={code}")
        ));
        assert!(!is_sign_in(VIEWER, "http://127.0.0.1:7300/"));
        assert!(!is_sign_in(VIEWER, "http://127.0.0.1:7300/?code=short"));
        assert!(!is_sign_in(
            VIEWER,
            &format!("http://127.0.0.1:7300/?code={code}0")
        ));
        assert!(!is_sign_in(
            VIEWER,
            &format!("http://elsewhere/?code={code}")
        ));
    }

    #[test]
    fn only_a_plain_viewer_route_is_taken() {
        for good in [
            "inbox/5846",
            "team/deft-pelican",
            "story/YGG-43",
            "project/RAL",
            "past/12",
        ] {
            assert!(valid_route(good), "{good}");
            assert_eq!(
                read_message(&message(Some(good))),
                Some(Some(good.to_owned()))
            );
        }
        for bad in [
            "",
            "/inbox/1",
            "inbox/1\"",
            "inbox/1';x",
            "team/a b",
            "a/../b",
            "inbox/1\nshow",
            "x#y",
            "http://x/",
        ] {
            assert!(!valid_route(bad), "{bad:?}");
        }
        assert!(!valid_route(&"a".repeat(201)));
        assert_eq!(go_to("inbox/5846"), "location.hash = \"#/inbox/5846\";");
        assert_eq!(read_message(&message(None)), Some(None));
        assert_eq!(read_message("show inbox/1\";alert(1)"), None);
        assert_eq!(read_message("open http://x/"), None);
        assert_eq!(read_message(""), None);
    }

    #[test]
    fn the_socket_is_the_sessions_own_and_the_pairings() {
        let config = Path::new("/home/x/.config/rally/client.json");
        let runtime = Path::new("/run/user/1000");
        let here = socket_for(config, Some(runtime));
        assert_eq!(here.parent().unwrap(), runtime.join("rally"));
        let name = here.file_name().unwrap().to_str().unwrap();
        assert!(
            name.starts_with("view-window-") && name.ends_with(".sock") && name.len() == 33,
            "{name}"
        );
        assert_eq!(
            socket_for(config, Some(runtime)),
            here,
            "the same each time"
        );
        let nested = socket_for(config, Some(Path::new("/tmp/nested-run")));
        assert_ne!(
            nested, here,
            "another session's runtime directory is another socket"
        );
        let other = socket_for(Path::new("/scratch/client.json"), Some(runtime));
        assert_ne!(other, here, "another pairing is another window");
        assert_eq!(
            socket_for(config, None),
            config.with_file_name(SOCKET_FILE),
            "no runtime directory: beside the pairing"
        );
        assert_eq!(
            socket_for(config, Some(Path::new("relative"))),
            config.with_file_name(SOCKET_FILE),
            "a relative one isn't trusted"
        );
    }

    #[test]
    fn nothing_answering_is_no_window_and_a_stale_socket_is_none_either() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(SOCKET_FILE);
        assert!(!steer(&socket, Some("inbox/1")), "no socket");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        assert!(socket.exists());
        assert!(!steer(&socket, None), "a socket nothing listens at");
    }

    #[test]
    fn an_open_window_is_steered_and_says_ok() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join(SOCKET_FILE);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let heard = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            stream.read_to_string(&mut line).unwrap();
            stream.write_all(b"ok\n").unwrap();
            line
        });
        assert!(steer(&socket, Some("team/deft-pelican")));
        assert_eq!(heard.join().unwrap(), "show team/deft-pelican\n");
    }

    #[test]
    fn the_geometry_is_kept_and_a_bad_one_made_sane() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        assert_eq!(Geometry::load(&path), Geometry::default(), "none kept yet");
        let g = Geometry {
            width: 900.0,
            height: 600.0,
            x: Some(40.0),
            y: Some(-20.0),
        };
        g.save(&path).unwrap();
        assert_eq!(Geometry::load(&path), g);
        std::fs::write(&path, r#"{"width": 3, "height": -5}"#).unwrap();
        let sane = Geometry::load(&path);
        assert_eq!((sane.width, sane.height), (MIN_WIDTH, MIN_HEIGHT));
        assert_eq!((sane.x, sane.y), (None, None));
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(Geometry::load(&path), Geometry::default());
    }

    #[test]
    fn xwayland_on_wayland_with_x_and_no_dmabuf_unless_chosen() {
        let on = |vars: &'static [&'static str]| move |name: &str| vars.contains(&name);
        let dmabuf = ("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        assert_eq!(
            linux_env(on(&["WAYLAND_DISPLAY", "DISPLAY"])),
            vec![("GDK_BACKEND", "x11"), dmabuf]
        );
        assert_eq!(
            linux_env(on(&["WAYLAND_DISPLAY"])),
            vec![dmabuf],
            "no X display"
        );
        assert_eq!(linux_env(on(&["DISPLAY"])), vec![dmabuf], "X already");
        assert_eq!(
            linux_env(on(&["WAYLAND_DISPLAY", "DISPLAY", "GDK_BACKEND"])),
            vec![dmabuf]
        );
        assert!(
            linux_env(on(&[
                "WAYLAND_DISPLAY",
                "DISPLAY",
                "GDK_BACKEND",
                "WEBKIT_DISABLE_DMABUF_RENDERER"
            ]))
            .is_empty(),
            "a choice made is kept"
        );
    }

    #[test]
    fn its_files_never_take_the_pairings_names() {
        let f = Files::beside(Path::new("/c/client.json"));
        for p in [&f.state, &f.data, &f.log, &f.socket] {
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(
                ![
                    "client.json",
                    crate::view::VIEWER_PAIRING,
                    "web-key",
                    crate::view::SETTINGS_FILE,
                    crate::view::RUN_FILE,
                    crate::view::LOG_FILE
                ]
                .contains(&name),
                "{name}"
            );
        }
    }
}
