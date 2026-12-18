use std::path::PathBuf;

pub struct Prepared {
    paths: Vec<PathBuf>,
    png: Option<Vec<u8>>,
    #[cfg(windows)]
    dib: Option<Vec<u8>>,
}

pub fn prepare(paths: Vec<PathBuf>) -> Result<Prepared, String> {
    if paths.is_empty() {
        return Err("nothing to copy".into());
    }
    let png = png_payload(&paths);
    #[cfg(windows)]
    let dib = png.as_deref().and_then(|bytes| {
        let image = image::load_from_memory_with_format(bytes, image::ImageFormat::Png).ok()?.into_rgba8();
        Some(dib_from_rgba(image.width(), image.height(), image.as_raw()))
    });
    Ok(Prepared {
        paths,
        png,
        #[cfg(windows)]
        dib,
    })
}

pub fn write(prepared: Prepared) -> Result<(), String> {
    os::copy(prepared)
}

fn png_payload(paths: &[PathBuf]) -> Option<Vec<u8>> {
    match paths {
        [path] if crate::thumbs::is_png(path) => std::fs::read(path).ok(),
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn dib_from_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let stride = width as usize * 4;
    if stride == 0 || height == 0 || stride.checked_mul(height as usize) != Some(rgba.len()) {
        return Vec::new();
    }
    let mut dib = Vec::with_capacity(40 + rgba.len());
    dib.extend(40u32.to_le_bytes());
    dib.extend(width.to_le_bytes());
    dib.extend(height.to_le_bytes());
    dib.extend(1u16.to_le_bytes());
    dib.extend(32u16.to_le_bytes());
    dib.extend(0u32.to_le_bytes());
    dib.extend((rgba.len() as u32).to_le_bytes());
    dib.resize(40, 0);
    for row in rgba.rchunks_exact(stride) {
        for pixel in row.chunks_exact(4) {
            dib.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    dib
}

/// `file://` uris, one per line, the way `text/uri-list` wants them. anything
/// outside the unreserved set gets percent-encoded, so spaces and non-ascii
/// names survive the trip
#[cfg(any(target_os = "linux", test))]
fn uri_list(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| file_uri(p) + "\r\n").collect()
}

#[cfg(any(target_os = "linux", test))]
fn file_uri(path: &std::path::Path) -> String {
    use std::fmt::Write as _;
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => uri.push(byte as char),
            _ => {
                // writing to a String can't fail
                let _ = write!(uri, "%{byte:02X}");
            }
        }
    }
    uri
}

/// a `CF_HDROP` payload: the `DROPFILES` header, then each path in utf-16
/// with a nul, then one more nul to end the list
#[cfg(any(windows, test))]
fn hdrop(paths: &[PathBuf]) -> Vec<u16> {
    // DROPFILES, as little-endian u16 pairs: pFiles = 20 (the header's own
    // size), pt.x, pt.y, fNC all 0, fWide = 1
    let mut out: Vec<u16> = vec![20, 0, 0, 0, 0, 0, 0, 0, 1, 0];
    for path in paths {
        out.extend(path.as_os_str().to_string_lossy().encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

#[cfg(target_os = "linux")]
mod os {
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
        PropMode, Property, SelectionNotifyEvent,
        SelectionRequestEvent, WindowClass, SELECTION_NOTIFY_EVENT,
    };
    use x11rb::protocol::Event;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;
    use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME};

    const FILE_TARGETS: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];
    const TEXT_TARGETS: [&str; 4] = ["UTF8_STRING", "text/plain;charset=utf-8", "text/plain", "STRING"];

    struct Offer {
        uris: String,
        gnome: String,
        png: Option<Vec<u8>>,
        text: String,
    }

    pub fn copy(prepared: super::Prepared) -> Result<(), String> {
        let uris = super::uri_list(&prepared.paths);
        let offer = Offer {
            gnome: format!("copy\n{}", uris.replace("\r\n", "\n").trim_end()),
            uris,
            png: prepared.png,
            text: prepared.paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n"),
        };
        let (ready, owned) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || serve(offer, ready))
            .map_err(|e| format!("couldn't start the clipboard thread: {e}"))?;
        owned.recv().map_err(|_| "the clipboard thread died".to_string())?
    }

    fn serve(offer: Offer, ready: mpsc::Sender<Result<(), String>>) {
        let owner = match take(&offer) {
            Ok(owner) => owner,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        if let Err(e) = answer(&owner, &offer) {
            log::warn!("clipboard: {e}");
        }
    }

    struct Owner {
        conn: RustConnection,
        window: u32,
        clipboard: Atom,
        targets: Atom,
        png: Atom,
        incr: Atom,
        files: Vec<Atom>,
        text: Vec<Atom>,
    }

    fn take(offer: &Offer) -> Result<Owner, String> {
        let (conn, screen) = x11rb::connect(None).map_err(|e| format!("no x11 display to put it on ({e})"))?;
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| e.to_string())?;
        let atom = |name: &str| -> Result<Atom, String> {
            Ok(conn.intern_atom(false, name.as_bytes()).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom)
        };
        let clipboard = atom("CLIPBOARD")?;
        let targets = atom("TARGETS")?;
        let png = atom("image/png")?;
        let incr = atom("INCR")?;
        let files = FILE_TARGETS.iter().map(|t| atom(t)).collect::<Result<Vec<_>, _>>()?;
        let text = TEXT_TARGETS.iter().map(|t| atom(t)).collect::<Result<Vec<_>, _>>()?;
        conn.set_selection_owner(window, clipboard, CURRENT_TIME).map_err(|e| e.to_string())?;
        let now = conn.get_selection_owner(clipboard).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?;
        if now.owner != window {
            return Err("something else holds the clipboard".into());
        }
        conn.flush().map_err(|e| e.to_string())?;
        log::debug!("clipboard: holding {} bytes of uris", offer.uris.len());
        Ok(Owner { conn, window, clipboard, targets, png, incr, files, text })
    }

    const TIMEOUT: Duration = Duration::from_secs(10);

    struct Transfer<'a> {
        window: u32,
        property: Atom,
        target: Atom,
        remaining: &'a [u8],
        deadline: Instant,
    }

    fn answer(owner: &Owner, offer: &Offer) -> Result<(), Box<dyn std::error::Error>> {
        let conn = &owner.conn;
        let limit = conn.maximum_request_bytes() - 32;
        let mut pending: Vec<Transfer> = Vec::new();
        let mut owned = true;
        loop {
            let now = Instant::now();
            for i in (0..pending.len()).rev() {
                if pending[i].deadline <= now {
                    let window = pending.swap_remove(i).window;
                    if !pending.iter().any(|t| t.window == window) {
                        let attrs = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
                        conn.change_window_attributes(window, &attrs)?;
                    }
                }
            }
            conn.flush()?;
            let event = if let Some(deadline) = pending.iter().map(|t| t.deadline).min() {
                let Some(event) = conn.poll_for_event()? else {
                    let mut fd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    let timeout = deadline.saturating_duration_since(Instant::now()).as_millis() as i32 + 1;
                    if unsafe { libc::poll(&mut fd, 1, timeout) } < 0 {
                        let err = std::io::Error::last_os_error();
                        if err.kind() != std::io::ErrorKind::Interrupted {
                            return Err(err.into());
                        }
                    }
                    continue;
                };
                event
            } else if owned {
                conn.wait_for_event()?
            } else {
                return Ok(());
            };
            match event {
                Event::SelectionRequest(req) if req.owner == owner.window => {
                    let property = if req.property == Atom::from(AtomEnum::NONE) { req.target } else { req.property };
                    let given = give(owner, offer, &req, property, limit, &mut pending)?;
                    let notify = SelectionNotifyEvent {
                        response_type: SELECTION_NOTIFY_EVENT,
                        sequence: 0,
                        time: req.time,
                        requestor: req.requestor,
                        selection: req.selection,
                        target: req.target,
                        property: if given { property } else { Atom::from(AtomEnum::NONE) },
                    };
                    conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
                }
                Event::PropertyNotify(ev) if ev.state == Property::DELETE => {
                    let Some(t) = pending.iter_mut().find(|t| t.window == ev.window && t.property == ev.atom) else {
                        continue;
                    };
                    let (chunk, rest) = t.remaining.split_at(limit.min(t.remaining.len()));
                    conn.change_property8(PropMode::APPEND, t.window, t.property, t.target, chunk)?;
                    t.remaining = rest;
                    t.deadline = if chunk.is_empty() { Instant::now() } else { Instant::now() + TIMEOUT };
                }
                Event::SelectionClear(ev) if ev.selection == owner.clipboard => owned = false,
                _ => {}
            }
        }
    }

    fn give<'a>(
        owner: &Owner, offer: &'a Offer, req: &SelectionRequestEvent, property: Atom,
        limit: usize, pending: &mut Vec<Transfer<'a>>,
    ) -> Result<bool, x11rb::errors::ConnectionError> {
        let conn = &owner.conn;
        let window = req.requestor;
        if pending.iter().any(|t| t.window == window && t.property == property) {
            return Ok(false);
        }
        if req.target == owner.targets {
            let mut list = vec![owner.targets];
            list.extend(&owner.files);
            if offer.png.is_some() {
                list.push(owner.png);
            }
            list.extend(&owner.text);
            return Ok(conn.change_property32(PropMode::REPLACE, window, property, AtomEnum::ATOM, &list)?.check().is_ok());
        }
        let body = if req.target == owner.png {
            let Some(png) = offer.png.as_deref() else { return Ok(false) };
            png
        } else if req.target == owner.files[0] {
            offer.uris.as_bytes()
        } else if req.target == owner.files[1] {
            offer.gnome.as_bytes()
        } else if owner.text.contains(&req.target) {
            offer.text.as_bytes()
        } else {
            return Ok(false);
        };
        if body.len() <= limit {
            return Ok(conn.change_property8(PropMode::REPLACE, window, property, req.target, body)?.check().is_ok());
        }
        let attrs = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        if conn.change_window_attributes(window, &attrs)?.check().is_err() {
            return Ok(false);
        }
        let length = u32::try_from(body.len()).unwrap_or(u32::MAX);
        let started = conn.change_property32(PropMode::REPLACE, window, property, owner.incr, &[length])?.check().is_ok();
        pending.push(Transfer {
            window, property, target: req.target, remaining: body,
            deadline: if started { Instant::now() + TIMEOUT } else { Instant::now() },
        });
        Ok(started)
    }
}

#[cfg(windows)]
mod os {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows_sys::Win32::System::Ole::{CF_DIB, CF_HDROP};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;

    unsafe fn set(format: u32, bytes: &[u8]) -> bool {
        if format == 0 || bytes.is_empty() {
            return false;
        }
        let global = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
        if global.is_null() {
            return false;
        }
        let dest = GlobalLock(global);
        if !dest.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dest.cast(), bytes.len());
            GlobalUnlock(global);
            if !SetClipboardData(format, global).is_null() {
                return true;
            }
        }
        GlobalFree(global);
        false
    }

    pub fn copy(prepared: super::Prepared) -> Result<(), String> {
        let files: Vec<u8> = super::hdrop(&prepared.paths).into_iter().flat_map(u16::to_le_bytes).collect();
        unsafe {
            if OpenClipboard(GetActiveWindow()) == 0 {
                return Err("another app has the clipboard open, try again".into());
            }
            let written = EmptyClipboard() != 0 && set(CF_HDROP as u32, &files);
            if written {
                if let Some(bytes) = prepared.png {
                    let format = RegisterClipboardFormatW(windows_sys::w!("PNG"));
                    set(format, &bytes);
                }
                if let Some(bytes) = prepared.dib {
                    set(CF_DIB as u32, &bytes);
                }
            }
            CloseClipboard();
            if written { Ok(()) } else { Err("windows refused the files".into()) }
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use cocoa::appkit::{NSPasteboard, NSPasteboardTypePNG};
    use cocoa::base::{id, nil, YES};
    use cocoa::foundation::{NSArray, NSAutoreleasePool, NSData, NSString, NSURL};

    pub fn copy(prepared: super::Prepared) -> Result<(), String> {
        unsafe {
            let pool = NSAutoreleasePool::new(nil);
            let urls: Vec<id> = prepared
                .paths
                .iter()
                .map(|p| NSURL::fileURLWithPath_(nil, NSString::alloc(nil).init_str(&p.to_string_lossy()).autorelease()))
                .collect();
            let pasteboard = NSPasteboard::generalPasteboard(nil);
            pasteboard.clearContents();
            let written = pasteboard.writeObjects(NSArray::arrayWithObjects(nil, &urls)) == YES;
            if written {
                if let Some(bytes) = prepared.png {
                    let data = NSData::dataWithBytes_length_(nil, bytes.as_ptr().cast(), bytes.len() as _);
                    pasteboard.addTypes_owner(NSArray::arrayWithObjects(nil, &[NSPasteboardTypePNG]), nil);
                    pasteboard.setData_forType(data, NSPasteboardTypePNG);
                }
            }
            pool.drain();
            if written {
                Ok(())
            } else {
                Err("the pasteboard refused the files".into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_readable_png_adds_an_image() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = root.join("../assets/framecorder-banner.png");
        assert_eq!(png_payload(std::slice::from_ref(&path)).unwrap(), include_bytes!("../../assets/framecorder-banner.png"));
        assert!(png_payload(&[path.clone(), path]).is_none());
        assert!(png_payload(&[root.join("Cargo.toml")]).is_none());
        assert!(png_payload(&[root.join("missing.png")]).is_none());
        assert!(crate::thumbs::is_png(std::path::Path::new("shot.PnG")));
    }

    #[test]
    fn dib_has_a_32_bit_header_and_bottom_up_bgra_rows() {
        let dib = dib_from_rgba(2, 2, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        assert_eq!(&dib[..16], &[40, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 1, 0, 32, 0]);
        assert_eq!(&dib[16..24], &[0, 0, 0, 0, 16, 0, 0, 0]);
        assert_eq!(&dib[24..40], &[0; 16]);
        assert_eq!(&dib[40..], &[11, 10, 9, 12, 15, 14, 13, 16, 3, 2, 1, 4, 7, 6, 5, 8]);
    }

    #[test]
    fn uris_keep_plain_paths_and_escape_the_rest() {
        let cases: [(&str, &str); 4] = [
            ("/home/me/Videos/framecorder/2026-11-05_15-42-00.mp4", "file:///home/me/Videos/framecorder/2026-11-05_15-42-00.mp4"),
            ("/home/me/my clips/a.mp4", "file:///home/me/my%20clips/a.mp4"),
            ("/home/me/Vidéos/ü.mp4", "file:///home/me/Vid%C3%A9os/%C3%BC.mp4"),
            ("/tmp/50% done #1.mp4", "file:///tmp/50%25%20done%20%231.mp4"),
        ];
        for (path, uri) in cases {
            assert_eq!(file_uri(std::path::Path::new(path)), uri, "{path}");
        }
        let two = uri_list(&[PathBuf::from("/a.mp4"), PathBuf::from("/b.mp4")]);
        assert_eq!(two, "file:///a.mp4\r\nfile:///b.mp4\r\n");
    }

    #[test]
    fn hdrop_is_a_wide_list_after_a_20_byte_header() {
        let got = hdrop(&[PathBuf::from(r"C:\v\a.mp4"), PathBuf::from(r"C:\v\b c.mp4")]);
        assert_eq!(&got[..2], &[20, 0], "pFiles points past the header");
        assert_eq!(got[8], 1, "fWide");
        let mut want: Vec<u16> = Vec::new();
        for p in [r"C:\v\a.mp4", r"C:\v\b c.mp4"] {
            want.extend(p.encode_utf16());
            want.push(0);
        }
        want.push(0);
        assert_eq!(&got[10..], &want[..]);
    }
}
