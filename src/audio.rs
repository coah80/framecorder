//! Captures game audio (the default output's monitor) and optionally the
//! microphone through PipeWire. Samples are handed to the muxer with a
//! CLOCK_MONOTONIC timestamp so they line up with the video.

use std::sync::mpsc::Sender;
use std::thread::JoinHandle;

use anyhow::{Context, Result};
use pipewire as pw;
use pw::spa;
use pw::spa::pod::Pod;

use crate::mux::Msg;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Game,
    Mic,
}

pub struct AudioChunk {
    pub source: Source,
    /// CLOCK_MONOTONIC time of the first sample, in nanoseconds.
    pub time_ns: u64,
    /// Interleaved stereo f32.
    pub samples: Vec<f32>,
}

struct Terminate;

pub struct Capture {
    stop: pw::channel::Sender<Terminate>,
    thread: Option<JoinHandle<()>>,
}

impl Capture {
    /// `mic` is the mic's PipeWire node name, None for SteamOS's mic (or the
    /// Frame's own when that's a Bluetooth headset).
    pub fn start(sources: Vec<Source>, mic: Option<String>, tx: Sender<Msg>) -> Result<Self> {
        let (stop, stop_rx) = pw::channel::channel::<Terminate>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let thread = std::thread::Builder::new()
            .name("audio".into())
            .spawn(move || {
                let result = run(sources, mic, tx, stop_rx, &ready_tx);
                if let Err(e) = result {
                    let _ = ready_tx.send(Err(e));
                }
            })?;

        ready_rx
            .recv()
            .context("audio thread died during startup")??;
        Ok(Self { stop, thread: Some(thread) })
    }

    pub fn stop(mut self) {
        let _ = self.stop.send(Terminate);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// How long to wait before connecting again after losing PipeWire.
const RECONNECT_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

fn run(
    sources: Vec<Source>,
    mic: Option<String>,
    tx: Sender<Msg>,
    stop_rx: pw::channel::Receiver<Terminate>,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    use std::cell::Cell;
    use std::rc::Rc;

    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("creating PipeWire loop")?;
    let stopping = Rc::new(Cell::new(false));
    let _stop = stop_rx.attach(mainloop.loop_(), {
        let (mainloop, stopping) = (mainloop.clone(), stopping.clone());
        move |_| {
            stopping.set(true);
            mainloop.quit()
        }
    });

    // PipeWire restarts now and then (on the Frame, starting a game can do
    // it), and streams on the old connection just go quiet. So: connect,
    // capture until the connection's lost, and connect again, until stopped.
    let mut first = true;
    loop {
        match capture(&mainloop, &stopping, &sources, mic.as_deref(), &tx, first.then_some(ready)) {
            Ok(()) => {}
            Err(e) if first => return Err(e),
            Err(e) => log::warn!("audio: {e:#}, trying again"),
        }
        first = false;
        if stopping.get() {
            return Ok(());
        }
        // a second's pause, while still hearing about being stopped
        let timer = mainloop.loop_().add_timer({
            let mainloop = mainloop.clone();
            move |_| mainloop.quit()
        });
        let _ = timer.update_timer(Some(RECONNECT_AFTER), None);
        mainloop.run();
        if stopping.get() {
            return Ok(());
        }
    }
}

/// One connection to PipeWire, capturing until it's lost or we're stopped.
fn capture(
    mainloop: &pw::main_loop::MainLoopRc,
    stopping: &std::rc::Rc<std::cell::Cell<bool>>,
    sources: &[Source],
    mic: Option<&str>,
    tx: &Sender<Msg>,
    ready: Option<&std::sync::mpsc::Sender<Result<()>>>,
) -> Result<()> {
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    let context = pw::context::ContextRc::new(mainloop, None).context("creating PipeWire context")?;
    let core = context.connect_rc(None).context("connecting to PipeWire")?;
    let lost = Rc::new(Cell::new(false));
    let _lost = core
        .add_listener_local()
        .error({
            let (mainloop, lost) = (mainloop.clone(), lost.clone());
            move |id, _seq, _res, message| {
                if id == pw::core::PW_ID_CORE {
                    log::warn!("audio: lost PipeWire ({message}), connecting again");
                    lost.set(true);
                    mainloop.quit();
                }
            }
        })
        .register();

    let recording_mic = sources.contains(&Source::Mic);
    let initial_mic = recording_mic.then(|| framecorder::mics::target(mic, &framecorder::mics::list())).flatten();
    if let Some(picked) = mic {
        if initial_mic.as_ref().map(|t| t.name.as_str()) != Some(picked) {
            match &initial_mic {
                Some(fallback) => log::warn!("audio: picked mic {picked} isn't available, using {}", fallback.name),
                None => log::warn!("audio: picked mic {picked} isn't available, waiting for a mic"),
            }
        }
    }

    let linked = Rc::new(RefCell::new(initial_mic.clone()));
    let linked_gone = Rc::new(Cell::new(false));
    let mic_failed = Rc::new(Cell::new(false));
    let next_mic: Rc<RefCell<Option<Option<framecorder::mics::Target>>>> = Rc::new(RefCell::new(None));
    let _watch = if recording_mic {
        match watch_mics(mainloop, &core, mic, linked.clone(), linked_gone.clone(), next_mic.clone()) {
            Ok(w) => Some(w),
            Err(e) => {
                log::warn!("audio: couldn't watch mics ({e:#})");
                None
            }
        }
    } else {
        None
    };

    let game_stream = if sources.contains(&Source::Game) {
        let s = open_stream(&core, Source::Game, None, tx.clone(), mainloop.clone(), lost.clone())?;
        log::info!("audio: capturing Game");
        Some(s)
    } else {
        None
    };

    let mut mic_stream = if recording_mic {
        match initial_mic.as_ref() {
            Some(target) => {
                let s = open_stream(&core, Source::Mic, Some(target), tx.clone(), mainloop.clone(), mic_failed.clone())?;
                log::info!("audio: capturing Mic from {}", target.name);
                Some(s)
            }
            None => {
                log::info!("audio: waiting for a mic");
                None
            }
        }
    } else {
        None
    };

    if let Some(ready) = ready {
        let _ = ready.send(Ok(()));
    }

    loop {
        mainloop.run();
        if stopping.get() || lost.get() {
            break;
        }
        if mic_failed.replace(false) {
            mic_stream = None;
            *linked.borrow_mut() = None;
            linked_gone.set(false);
            if next_mic.borrow().is_none() {
                continue;
            }
        }
        let Some(target) = next_mic.borrow_mut().take() else {
            break;
        };
        mic_stream = None;
        if let Some(ref target) = target {
            match open_stream(&core, Source::Mic, Some(target), tx.clone(), mainloop.clone(), mic_failed.clone()) {
                Ok(s) => {
                    mic_stream = Some(s);
                    log::info!("audio: capturing Mic from {}", target.name);
                }
                Err(e) => {
                    log::warn!("audio: couldn't open Mic stream ({e:#}), connecting again");
                    lost.set(true);
                    break;
                }
            }
        } else {
            log::info!("audio: no mic available, waiting");
        }
        *linked.borrow_mut() = target;
        linked_gone.set(false);
    }

    drop(mic_stream);
    drop(game_stream);
    drop(_watch);
    Ok(())
}

const SETTLE: std::time::Duration = std::time::Duration::from_millis(250);

type MetadataEntry = (u32, pw::metadata::MetadataListener, pw::metadata::Metadata);

struct MicWatch<'l> {
    _found: pw::channel::AttachedReceiver<'l, (u64, Option<framecorder::mics::Target>)>,
    _listener: pw::registry::Listener,
    _metadata: std::rc::Rc<std::cell::RefCell<Vec<MetadataEntry>>>,
    _registry: pw::registry::RegistryRc,
}

fn watch_mics<'l>(
    mainloop: &'l pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    picked: Option<&str>,
    linked: std::rc::Rc<std::cell::RefCell<Option<framecorder::mics::Target>>>,
    linked_gone: std::rc::Rc<std::cell::Cell<bool>>,
    next_mic: std::rc::Rc<std::cell::RefCell<Option<Option<framecorder::mics::Target>>>>,
) -> Result<MicWatch<'l>> {
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;
    use std::sync::mpsc::RecvTimeoutError;

    let (poke, pokes) = std::sync::mpsc::channel::<u64>();
    let (found_tx, found_rx) = pw::channel::channel::<(u64, Option<framecorder::mics::Target>)>();
    let latest = Rc::new(Cell::new(0u64));
    let picked = picked.map(String::from);
    std::thread::Builder::new().name("audio-mics".into()).spawn(move || {
        while let Ok(mut seq) = pokes.recv() {
            loop {
                match pokes.recv_timeout(SETTLE) {
                    Ok(s) => seq = s,
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            let target = framecorder::mics::target(picked.as_deref(), &framecorder::mics::list());
            let _ = found_tx.send((seq, target));
        }
    })?;

    let found = found_rx.attach(mainloop.loop_(), {
        let (mainloop, linked, linked_gone, next_mic, latest) =
            (mainloop.clone(), linked.clone(), linked_gone.clone(), next_mic, latest.clone());
        move |(seq, target)| {
            if seq != latest.get() {
                return;
            }
            let changed = target != *linked.borrow() || (target.is_some() && linked_gone.get());
            if changed {
                match target.as_ref() {
                    Some(t) => log::info!("audio: mic is now {}, linking it", t.name),
                    None => log::info!("audio: mic is gone"),
                }
                *next_mic.borrow_mut() = Some(target);
                mainloop.quit();
            }
        }
    });

    let registry = core.get_registry_rc().context("watching mics")?;
    let metadata = Rc::new(RefCell::new(Vec::new()));
    let nodes = Rc::new(RefCell::new(HashMap::<u32, (String, bool)>::new()));
    let listener = registry
        .add_listener_local()
        .global({
            let (registry, metadata, nodes, poke, latest) =
                (registry.downgrade(), metadata.clone(), nodes.clone(), poke.clone(), latest.clone());
            move |global| {
                let Some(props) = global.props else { return };
                match global.type_ {
                    pw::types::ObjectType::Node => {
                        let class = props.get("media.class");
                        let is_source = class.is_some_and(framecorder::mics::is_source_class);
                        let is_sink = class == Some("Audio/Sink");
                        if is_source || is_sink {
                            if let Some(name) = props.get("node.name") {
                                nodes.borrow_mut().insert(global.id, (name.to_string(), is_source));
                                if is_source {
                                    let seq = latest.get().wrapping_add(1);
                                    latest.set(seq);
                                    let _ = poke.send(seq);
                                }
                            }
                        }
                    }
                    pw::types::ObjectType::Metadata if props.get("metadata.name") == Some("default") => {
                        let Some(registry) = registry.upgrade() else { return };
                        let Ok(bound) = registry.bind::<pw::metadata::Metadata, _>(global) else { return };
                        let (poke, latest) = (poke.clone(), latest.clone());
                        let listener = bound
                            .add_listener_local()
                            .property(move |_, key, _, _| {
                                if key.is_none_or(|k| k == "default.audio.source") {
                                    let seq = latest.get().wrapping_add(1);
                                    latest.set(seq);
                                    let _ = poke.send(seq);
                                }
                                0
                            })
                            .register();
                        metadata.borrow_mut().push((global.id, listener, bound));
                    }
                    _ => {}
                }
            }
        })
        .global_remove({
            let metadata = metadata.clone();
            move |id| {
                metadata.borrow_mut().retain(|(gid, _, _)| *gid != id);
                if let Some((name, is_source)) = nodes.borrow_mut().remove(&id) {
                    let was_linked = linked.borrow().as_ref().is_some_and(|t| t.name == name);
                    if was_linked {
                        linked_gone.set(true);
                    }
                    if is_source || was_linked {
                        let seq = latest.get().wrapping_add(1);
                        latest.set(seq);
                        let _ = poke.send(seq);
                    }
                }
            }
        })
        .register();

    Ok(MicWatch { _found: found, _listener: listener, _metadata: metadata, _registry: registry })
}

type Stream<'c> = (pw::stream::StreamListener<()>, pw::stream::StreamBox<'c>);

fn open_stream<'c>(
    core: &'c pw::core::CoreRc,
    source: Source,
    target: Option<&framecorder::mics::Target>,
    tx: Sender<Msg>,
    mainloop: pw::main_loop::MainLoopRc,
    failed: std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<Stream<'c>> {
    let mut props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Production",
        *pw::keys::APP_NAME => "framecorder",
        *pw::keys::NODE_NAME => match source {
            Source::Game => "framecorder-game",
            Source::Mic => "framecorder-mic",
        },
    };
    if source == Source::Game {
        props.insert("stream.capture.sink", "true");
        // Listening in shouldn't keep the speakers awake when nothing plays.
        props.insert("node.passive", "true");
    }
    if let Some(target) = target {
        if target.capture_sink {
            props.insert("stream.capture.sink", "true");
        }
        props.insert("target.object", target.name.clone());
        props.insert("node.dont-fallback", "true");
        props.insert("node.dont-move", "true");
        props.insert("node.dont-reconnect", "true");
        props.insert("node.linger", "true");
    }

    let stream = pw::stream::StreamBox::new(core, "framecorder", props).context("creating audio stream")?;

    let listener = stream
        .add_local_listener_with_user_data(())
        .state_changed(move |_, _, _, new| {
            // a stream PipeWire's given up on: start over with a fresh connection
            if let pw::stream::StreamState::Error(e) = new {
                log::warn!("audio: {source:?} stream failed ({e})");
                failed.set(true);
                mainloop.quit();
            }
        })
        .process(move |stream, _| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let chunk = data.chunk();
            let (offset, size) = (chunk.offset() as usize, chunk.size() as usize);
            let Some(bytes) = data.data() else { return };
            let Some(bytes) = bytes.get(offset..offset + size) else { return };

            let samples: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            let frames = samples.len() as u64 / CHANNELS as u64;
            let duration = frames * 1_000_000_000 / RATE as u64;
            // The graph clock says when this cycle started, which doesn't
            // wobble with how late our callback runs. The samples are that
            // cycle's worth, minus however long they took to reach us.
            let time_ns = match stream.time() {
                Ok(t) if t.now() > 0 => {
                    let rate = t.rate();
                    let delay = if rate.denom > 0 { t.delay() * rate.num as i64 * 1_000_000_000 / rate.denom as i64 } else { 0 };
                    (t.now() - delay.max(0)).max(0) as u64
                }
                _ => crate::clock::now().as_nanos() as u64,
            }
            .saturating_sub(duration);
            let _ = tx.send(Msg::Audio(AudioChunk { source, time_ns, samples }));
        })
        .register()
        .context("registering audio callback")?;

    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(RATE);
    info.set_channels(CHANNELS);
    let mut position = [0u32; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);

    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .context("building audio format")?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&bytes).context("building audio format")?];

    stream
        .connect(
            spa::utils::Direction::Input,
            None,
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .context("connecting audio stream")?;

    Ok((listener, stream))
}
