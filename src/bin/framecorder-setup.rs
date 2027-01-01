//! What the installer runs once the release is downloaded:
//! puts framecorder where it lives on the headset and starts its services.
//! Safe to run again, it's how updates get installed too.

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_target(false)
        .init();
    let mut args = std::env::args().skip(1);
    let result = match args.next().as_deref() {
        // What the update timer runs, every few hours.
        Some("--update") => framecorder::setup::update(),
        // Whether there's an update, as JSON, for framecorder-sync.
        Some("--check") => framecorder::setup::check().map(|json| println!("{json}")),
        Some("--channel") => {
            let channel = args.next().as_deref().and_then(framecorder::setup::Channel::parse);
            match (channel, args.next().as_deref(), args.next()) {
                (Some(ch), flag @ (None | Some("--apply")), None) => framecorder::setup::set_channel(ch, flag.is_some()),
                _ => Err(anyhow::anyhow!("use --channel release or --channel nightly, optionally followed by --apply")),
            }
        }
        // The new release's installer, run by the old one's --update.
        Some("--update-install") => framecorder::setup::run(false).map(|_| ()),
        // The installer's unlock, once it has the password.
        Some("--unlock") => framecorder::setup::unlock(),
        _ => framecorder::setup::run(true).map(|report| {
            for line in report.lines() {
                log::info!("{line}");
            }
        }),
    };
    if let Err(e) = result {
        log::error!("{e:#}");
        std::process::exit(1);
    }
}
