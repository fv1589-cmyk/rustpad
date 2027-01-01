// Rustpad — a Notepad++-style editor for ZorinOS, in pure Rust.

#![allow(dead_code)]
#![allow(unused_imports)]

mod app;
mod bench;
mod config;
mod document;
mod encoding;
mod grep;
mod highlight;

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

#[cfg(target_os = "linux")]
use std::os::unix::net::{UnixListener, UnixStream};

/// Window icon rasterized from many-notes.svg (256×256 RGBA PNG).
const ICON_PNG: &[u8] = include_bytes!("../icon.png");

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--bench") {
        let dir = args
            .iter()
            .find(|a| a.as_str() != "--bench")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("bench"));
        bench::run(&dir);
        return Ok(());
    }
    let files: Vec<PathBuf> = args.into_iter().map(PathBuf::from).collect();

    // Single instance: if a rustpad is already running, hand it the file list
    // over its IPC socket and exit — no second window.
    #[cfg(target_os = "linux")]
    if let Some(mut stream) = try_connect_instance() {
        let payload: String = files
            .iter()
            .map(|p| format!("{}\u{0}", p.display()))
            .collect();
        use std::io::Write;
        let _ = stream.write_all(payload.as_bytes());
        let _ = stream.flush();
        return Ok(());
    }

    // First instance: own the socket; a background thread forwards received
    // file lists to the app loop over an mpsc channel.
    let (tx, rx): (
        std::sync::mpsc::Sender<Vec<PathBuf>>,
        Receiver<Vec<PathBuf>>,
    ) = channel();
    #[cfg(target_os = "linux")]
    let listener = spawn_ipc_listener(tx);

    let icon_img = image::load_from_memory(ICON_PNG)
        .map(|img| img.to_rgba8())
        .unwrap_or_else(|_| image::RgbaImage::new(1, 1));
    let (icon_w, icon_h) = icon_img.dimensions();
    let icon_rgba = icon_img.into_raw();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([420.0, 320.0])
            .with_icon(egui::viewport::IconData {
                rgba: icon_rgba.clone(),
                width: icon_w,
                height: icon_h,
            }),
        ..Default::default()
    };
    eframe::run_native(
        "Rustpad",
        options,
        Box::new(move |cc| {
            // egui-winit's builder icon never lands in `_NET_WM_ICON` on some
            // X11 stacks (the property gets cleared around map time), so set
            // it ourselves and re-assert until it sticks.
            #[cfg(target_os = "linux")]
            set_x11_window_icon(&icon_rgba, icon_w, icon_h);
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Box::new(app::RustpadApp::new(files, Some(rx)))
        }),
    )?;
    // Keep the listener alive for the process lifetime (drop closes socket).
    #[cfg(target_os = "linux")]
    drop(listener);
    Ok(())
}

#[cfg(target_os = "linux")]
fn ipc_socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("rustpad.sock")
}

/// Connect to a running instance's socket, if one answers.
#[cfg(target_os = "linux")]
fn try_connect_instance() -> Option<UnixStream> {
    UnixStream::connect(ipc_socket_path()).ok()
}

/// Bind the IPC socket (removing a stale one from a crashed run) and serve it
/// from a background thread: each connection delivers NUL-separated paths.
#[cfg(target_os = "linux")]
fn spawn_ipc_listener(tx: std::sync::mpsc::Sender<Vec<PathBuf>>) -> Option<UnixListener> {
    let path = ipc_socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let thread_listener = listener.try_clone().ok()?;
    std::thread::spawn(move || {
        use std::io::Read;
        for stream in thread_listener.incoming() {
            let Ok(stream) = stream else { continue };
            const IPC_MAX_PAYLOAD: usize = 1 << 20; // 1 MiB
            let mut payload = String::with_capacity(IPC_MAX_PAYLOAD);
            if stream
                .take(IPC_MAX_PAYLOAD as u64)
                .read_to_string(&mut payload)
                .is_err()
            {
                continue;
            }
            if payload.len() >= IPC_MAX_PAYLOAD {
                continue; // skip truncated/payload-at-cap
            }
            let paths: Vec<PathBuf> = payload
                .split('\0')
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            let _ = tx.send(paths);
        }
    });
    Some(listener)
}

/// Packs RGBA pixels into the `_NET_WM_ICON` cardinal layout: width, height,
/// then ARGB32 per pixel with bytes stored in b,g,r,a order.
#[cfg(target_os = "linux")]
fn icon_cardinals(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut data: Vec<u8> = Vec::with_capacity(8 + rgba.len());
    data.extend_from_slice(&width.to_le_bytes());
    data.extend_from_slice(&height.to_le_bytes());
    for px in rgba.chunks_exact(4) {
        data.push(px[2]);
        data.push(px[1]);
        data.push(px[0]);
        data.push(px[3]);
    }
    data
}

/// Writes `_NET_WM_ICON` onto our own X11 window (matched by `_NET_WM_PID`,
/// falling back to WM_CLASS), then re-asserts it from a background thread:
/// some stacks clear the property around map time, so one early write does
/// not stick. Silent no-op outside X11 or on any failure.
#[cfg(target_os = "linux")]
fn set_x11_window_icon(rgba: &[u8], width: u32, height: u32) {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, PropMode};

    let Ok((conn, _screen)) = x11rb::connect(None) else {
        return;
    };
    fn intern<C: x11rb::connection::Connection + ?Sized>(conn: &C, name: &[u8]) -> u32 {
        match conn.intern_atom(false, name) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => reply.atom,
                Err(_) => 0,
            },
            Err(_) => 0,
        }
    }
    let pid_atom = intern(&conn, b"_NET_WM_PID");
    let class_atom = intern(&conn, b"WM_CLASS");
    let icon_atom = intern(&conn, b"_NET_WM_ICON");
    let cardinal_atom = intern(&conn, b"CARDINAL");
    let string_atom = intern(&conn, b"STRING");
    if [pid_atom, class_atom, icon_atom, cardinal_atom, string_atom]
        .iter()
        .any(|atom| *atom == 0)
    {
        return;
    }
    let pid = std::process::id();

    let mut window_id = 0u32;
    for root in &conn.setup().roots {
        let tree = match conn.query_tree(root.root) {
            Ok(cookie) => match cookie.reply() {
                Ok(tree) => tree,
                Err(_) => continue,
            },
            Err(_) => continue,
        };
        for child in tree.children.iter() {
            let pid_matches = match conn.get_property(false, *child, pid_atom, cardinal_atom, 0, 1)
            {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) if reply.value.len() >= 4 => {
                        u32::from_le_bytes([
                            reply.value[0],
                            reply.value[1],
                            reply.value[2],
                            reply.value[3],
                        ]) == pid
                    }
                    _ => false,
                },
                Err(_) => false,
            };
            let class_matches = !pid_matches
                && match conn.get_property(false, *child, class_atom, string_atom, 0, 128) {
                    Ok(cookie) => match cookie.reply() {
                        Ok(reply) => String::from_utf8_lossy(&reply.value).contains("rustpad"),
                        Err(_) => false,
                    },
                    Err(_) => false,
                };
            if pid_matches || class_matches {
                window_id = *child;
                break;
            }
        }
        if window_id != 0 {
            break;
        }
    }
    if window_id == 0 {
        return;
    }

    let data = icon_cardinals(rgba, width, height);
    let item_count = (data.len() / 4) as u32;
    let res0 = conn.change_property(
        PropMode::REPLACE,
        window_id,
        icon_atom,
        cardinal_atom,
        32,
        item_count,
        &data,
    );
    let _ = res0;
    let _ = conn.flush();

    // Re-assert for the first ~3s: something clears the property around map
    // time (~0.1-0.6s in), and a single early write does not stick.
    std::thread::spawn(move || {
        use x11rb::protocol::xproto::{ConnectionExt as _, PropMode};
        let Ok((conn, _screen)) = x11rb::connect(None) else {
            return;
        };
        for _tick in 0..12 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let res = conn.change_property(
                PropMode::REPLACE,
                window_id,
                icon_atom,
                cardinal_atom,
                32,
                item_count,
                &data,
            );

            let _ = res;
            let _ = conn.flush();
        }
    });
}

impl eframe::App for app::RustpadApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update(ctx);
    }
}
