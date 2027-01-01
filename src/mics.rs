use std::collections::HashSet;
use std::process::Command;

use serde_json::Value;

const FRAME_MIC: &str = "alsa_loopback_device.alsa_input.platform-sound.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mic {
    pub name: String,
    pub label: String,
    pub default: bool,
    #[allow(dead_code)]
    pub capture_sink: bool,
}

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub capture_sink: bool,
}

#[allow(dead_code)]
pub fn is_source_class(class: &str) -> bool {
    matches!(class, "Audio/Source" | "Audio/Source/Virtual" | "Audio/Duplex")
}

fn prop_true(v: &Value) -> bool {
    v.as_bool() == Some(true) || v.as_str() == Some("true")
}

pub fn list() -> Vec<Mic> {
    match Command::new("pw-dump").output() {
        Ok(out) if out.status.success() => parse(&String::from_utf8_lossy(&out.stdout)),
        Ok(out) => {
            log::warn!("pw-dump failed: {}", String::from_utf8_lossy(&out.stderr).trim());
            Vec::new()
        }
        Err(e) => {
            log::warn!("couldn't run pw-dump: {e}");
            Vec::new()
        }
    }
}

pub fn parse(dump: &str) -> Vec<Mic> {
    let Ok(Value::Array(objects)) = serde_json::from_str::<Value>(dump) else { return Vec::new() };
    let default = objects
        .iter()
        .filter(|o| o["props"]["metadata.name"] == "default")
        .flat_map(|o| o["metadata"].as_array().into_iter().flatten())
        .find(|m| m["key"] == "default.audio.source")
        .and_then(|m| m["value"]["name"].as_str())
        .map(String::from);
    let nodes: Vec<&Value> = objects
        .iter()
        .filter(|o| o["type"] == "PipeWire:Interface:Node")
        .map(|o| &o["info"]["props"])
        .collect();
    let sources: Vec<&Value> = nodes
        .iter()
        .copied()
        .filter(|p| p["media.class"].as_str().is_some_and(is_source_class))
        .collect();
    let default_sink = default.as_deref().and_then(|name| {
        nodes
            .iter()
            .copied()
            .find(|p| p["media.class"] == "Audio/Sink" && p["node.name"] == name)
    });
    let bluetooth = |name: &str| {
        sources
            .iter()
            .any(|p| p["node.name"] == name && (prop_true(&p["bluez5.loopback"]) || p["device.api"] == "bluez5"))
    };
    let loopback = |p: &Value| prop_true(&p["alsa.loopback"]) || prop_true(&p["bluez5.loopback"]);
    let wrapped: Vec<&Value> = sources
        .iter()
        .filter(|p| loopback(p))
        .map(|p| &p["device.id"])
        .filter(|id| !id.is_null())
        .collect();
    let hidden = |p: &Value| {
        prop_true(&p["steamos.mic_filter"])
            || prop_true(&p["filter.smart"])
            || !p["wireplumber.is-virtual"].is_null()
            || prop_true(&p["node.create-loopback"])
            || (!loopback(p) && !p["device.id"].is_null() && wrapped.contains(&&p["device.id"]))
            || p["device.class"] == "monitor"
    };
    let mut seen = HashSet::new();
    let mut mics: Vec<Mic> = sources
        .iter()
        .copied()
        .chain(default_sink)
        .filter(|p| !hidden(p))
        .filter_map(|p| {
            let name = p["node.name"].as_str().filter(|n| valid_name(n))?;
            if !seen.insert(name.to_string()) {
                return None;
            }
            let label = if name.starts_with(FRAME_MIC) {
                "Frame"
            } else {
                p["node.description"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .or_else(|| p["node.nick"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or(name)
            };
            let capture_sink = matches!(p["media.class"].as_str(), Some("Audio/Duplex" | "Audio/Sink"));
            Some(Mic {
                default: false,
                name: name.to_string(),
                label: label.to_string(),
                capture_sink,
            })
        })
        .collect();
    mics.sort_by_key(|m| (m.label != "Frame", m.label.clone(), m.name.clone()));
    let fallback = || {
        mics.iter()
            .position(|m| m.name.starts_with(FRAME_MIC))
            .or_else(|| mics.iter().position(|m| !bluetooth(&m.name)))
    };
    let wrapped_default = |name: &str| {
        let prefixed = format!("alsa_loopback_device.{name}");
        if let Some(i) = mics.iter().position(|m| m.name == prefixed) {
            return Some(i);
        }
        let dev = sources
            .iter()
            .find(|p| p["node.name"] == name && !p["device.id"].is_null())
            .map(|p| &p["device.id"])?;
        let wrapper_name = sources
            .iter()
            .find(|p| loopback(p) && &p["device.id"] == dev)
            .and_then(|p| p["node.name"].as_str())?;
        mics.iter().position(|m| m.name == wrapper_name)
    };
    let used = match default.as_deref() {
        Some(name) if bluetooth(name) => fallback(),
        Some(name) => mics
            .iter()
            .position(|m| m.name == name)
            .or_else(|| wrapped_default(name))
            .or_else(fallback),
        None => fallback(),
    };
    if let Some(i) = used {
        mics[i].default = true;
    }
    mics
}

#[allow(dead_code)]
pub fn target(picked: Option<&str>, mics: &[Mic]) -> Option<Target> {
    if mics.is_empty() {
        return picked.map(|name| Target { name: name.to_string(), capture_sink: false });
    }
    let listed = |m: &&Mic| picked == Some(m.name.as_str());
    mics.iter()
        .find(listed)
        .or_else(|| mics.iter().find(|m| m.default))
        .map(|m| Target { name: m.name.clone(), capture_sink: m.capture_sink })
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.trim() == name
        && !name.starts_with('-')
        && name.chars().all(|c| !c.is_control() && !";|&$`\\\"'<>".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FRAME: &str = "alsa_loopback_device.alsa_input.platform-sound.HiFi__Mic__source";
    const YETI: &str = "alsa_loopback_device.alsa_input.usb-Blue_Yeti-00.analog-stereo";
    const HEADSET: &str = "bluez_input.00_1B_66_A1_B2_C3";
    const HEADSET_RAW: &str = "bluez_input.00_1B_66_A1_B2_C3.0";

    fn node(name: &str, description: &str, class: &str, extra: Value) -> Value {
        let mut props = json!({"media.class": class, "node.name": name, "node.description": description});
        props.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        json!({"type": "PipeWire:Interface:Node", "info": {"props": props}})
    }

    fn dump(default: &str) -> String {
        let filter = || json!({"node.virtual": true, "steamos.mic_filter": true});
        let raw = |id: u32| json!({"device.api": "alsa", "device.id": id, "node.create-loopback": true});
        let src = |name: &str, desc: &str, extra: Value| node(name, desc, "Audio/Source", extra);
        json!([
            src("eq_source", "Mic EQ", filter()),
            src("echo_cancel_source", "Echo-Cancel Source", filter()),
            src("echo_cancel_fallback_source", "Echo-Cancel Source", filter()),
            src("ns_source", "Noise Suppressor", filter()),
            src("smart_filter", "Smart Filter", json!({"filter.smart": true})),
            src("wp_virtual", "WP Virtual", json!({"wireplumber.is-virtual": true})),
            src("alsa_input.platform-sound.HiFi__Mic__source", "Built-in Audio Capture", raw(67)),
            src(FRAME, "Built-in Audio Capture", json!({"alsa.loopback": true, "node.virtual": false})),
            src("alsa_input.usb-Blue_Yeti-00.analog-stereo", "Yeti Stereo Microphone", raw(80)),
            src(YETI, "Yeti Stereo Microphone", json!({"alsa.loopback": true})),
            src("bluez_input.00_1B_66_A1_B2_C3.0", "Moded Headset", json!({"device.api": "bluez5", "device.id": 90})),
            src(HEADSET, "Moded Headset", json!({"bluez5.loopback": true, "device.id": 90, "node.virtual": false})),
            src("speakers.monitor", "Monitor of Speakers", json!({"device.class": "monitor"})),
            node("speakers", "Speakers", "Audio/Sink", json!({})),
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"}, "metadata": [
                {"key": "default.audio.source", "value": {"name": default}},
            ]},
        ])
        .to_string()
    }

    #[test]
    fn only_mics_apps_may_record_count_and_the_frame_comes_first() {
        let mics = parse(&dump(FRAME));
        let picked: Vec<_> = mics
            .iter()
            .map(|m| (m.label.as_str(), m.name.as_str(), m.default, m.capture_sink))
            .collect();
        assert_eq!(
            picked,
            [
                ("Frame", FRAME, true, false),
                ("Moded Headset", HEADSET, false, false),
                ("Yeti Stereo Microphone", YETI, false, false),
            ]
        );
        assert!(mics.iter().all(|m| valid_name(&m.name)));
        assert!(parse("not json").is_empty());
    }

    #[test]
    fn a_bluetooth_headset_steamos_defaults_to_is_only_recorded_when_picked() {
        let t = |name: &str| Target { name: name.to_string(), capture_sink: false };
        for bt_default in [HEADSET, HEADSET_RAW] {
            let mics = parse(&dump(bt_default));
            let defaults: Vec<_> = mics.iter().filter(|m| m.default).map(|m| m.name.as_str()).collect();
            assert_eq!(defaults, [FRAME]);
            assert_eq!(target(None, &mics), Some(t(FRAME)));
            assert_eq!(target(Some("alsa_input.unplugged"), &mics), Some(t(FRAME)));
            assert_eq!(target(Some(HEADSET), &mics), Some(t(HEADSET)));
        }

        let only_bt = json!([
            node(HEADSET, "Moded Headset", "Audio/Source", json!({"bluez5.loopback": true, "device.id": 90, "node.virtual": false})),
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"}, "metadata": [
                {"key": "default.audio.source", "value": {"name": HEADSET}},
            ]},
        ])
        .to_string();
        let mics = parse(&only_bt);
        assert_eq!(target(None, &mics), None);
        assert_eq!(target(Some(HEADSET), &mics), Some(t(HEADSET)));

        let usb_and_bt = json!([
            node(YETI, "Yeti Stereo Microphone", "Audio/Source", json!({"alsa.loopback": true})),
            node(HEADSET, "Moded Headset", "Audio/Source", json!({"bluez5.loopback": true, "device.id": 90, "node.virtual": false})),
            {"type": "PipeWire:Interface:Metadata", "props": {"metadata.name": "default"}, "metadata": [
                {"key": "default.audio.source", "value": {"name": HEADSET}},
            ]},
        ])
        .to_string();
        let mics = parse(&usb_and_bt);
        assert_eq!(target(None, &mics), Some(t(YETI)));

        let mics = parse(&dump(YETI));
        assert_eq!(target(None, &mics), Some(t(YETI)));
        assert_eq!(target(None, &[]), None);
        assert_eq!(target(Some(HEADSET), &[]), Some(t(HEADSET)));
    }

    #[test]
    fn virtual_and_soundboard_default_sources_are_listed_and_selected() {
        let with_node = |extra_node: Value, default: &str| {
            let mut objects: Vec<Value> = serde_json::from_str(&dump(default)).unwrap();
            objects.push(extra_node);
            parse(&Value::Array(objects).to_string())
        };

        let mics = with_node(node("Soundboard Mic", "Soundboard", "Audio/Source/Virtual", json!({})), "Soundboard Mic");
        assert_eq!(
            target(None, &mics),
            Some(Target { name: "Soundboard Mic".into(), capture_sink: false })
        );
        assert!(mics.iter().any(|m| m.name == "Soundboard Mic" && m.label == "Soundboard" && m.default && !m.capture_sink));

        let mics = with_node(
            node("sb_loopback", "Soundboard Loopback", "Audio/Source", json!({"node.virtual": true})),
            "sb_loopback",
        );
        assert_eq!(
            target(None, &mics),
            Some(Target { name: "sb_loopback".into(), capture_sink: false })
        );

        let mics = with_node(
            node("sb_duplex", "Soundboard Duplex", "Audio/Duplex", json!({"node.virtual": true})),
            "sb_duplex",
        );
        assert_eq!(
            target(None, &mics),
            Some(Target { name: "sb_duplex".into(), capture_sink: true })
        );

        let mics = with_node(node("sb_sink", "Soundboard Sink", "Audio/Sink", json!({})), "sb_sink");
        assert_eq!(
            target(None, &mics),
            Some(Target { name: "sb_sink".into(), capture_sink: true })
        );
        assert!(!mics.iter().any(|m| m.name == "speakers"));

        let mics = parse(&dump("alsa_input.usb-Blue_Yeti-00.analog-stereo"));
        assert_eq!(target(None, &mics), Some(Target { name: YETI.into(), capture_sink: false }));

        for fallback_default in ["missing_node", "smart_filter", "wp_virtual", "eq_source"] {
            let mics = parse(&dump(fallback_default));
            assert_eq!(
                target(None, &mics),
                Some(Target { name: FRAME.into(), capture_sink: false }),
                "{fallback_default}"
            );
        }

        let no_default = json!([
            node(FRAME, "Built-in Audio Capture", "Audio/Source", json!({"alsa.loopback": true, "node.virtual": false})),
        ])
        .to_string();
        assert_eq!(
            target(None, &parse(&no_default)),
            Some(Target { name: FRAME.into(), capture_sink: false })
        );
    }

    #[test]
    fn names_that_could_break_a_command_line_are_refused() {
        for bad in ["", " a", "a ", "a\nb", "a\0b", "x;rm", "a|b", "--mic", &"a".repeat(201)] {
            assert!(!valid_name(bad), "{bad}");
        }
        for good in [
            "alsa_input.usb-Blue_Yeti-00.analog-stereo",
            "Soundboard Mic",
            "Soundboard (Virtual)",
            "_sb/mic",
        ] {
            assert!(valid_name(good), "{good}");
        }
    }
}
