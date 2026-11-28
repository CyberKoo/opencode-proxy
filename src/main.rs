//! Process entry point: parse the command line, initialize logging, build the
//! shared application and run the server.

use clap::Parser;
use opencode_proxy::app::App;
use opencode_proxy::cli::Cli;
use opencode_proxy::http::server;
use time::UtcOffset;
use time::macros::format_description;
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::time::OffsetTime;

/// Filter used when `RUST_LOG` is not set.
const DEFAULT_LOG: &str = "opencode_proxy=info";

fn main() {
    let cli = Cli::parse();

    // Logging is set up here rather than inside `run`: the local UTC offset can
    // only be read while the process is still single-threaded.
    init_tracing();

    run(cli);
}

/// Serves until the process is asked to stop.
#[tokio::main]
async fn run(cli: Cli) {
    let app = match App::build(&cli) {
        Ok(app) => app,
        Err(err) => exit(&format!("could not build the HTTP client: {err}"), 2),
    };

    if let Some(interval) = cli.keepwarm() {
        app.upstream.spawn_warmer(interval);
    }

    info!(
        listen = %cli.listen,
        upstream = %app.upstream.origin(),
        session_header = %cli.session_header,
        keepwarm_secs = cli.keepwarm_secs,
        "listening — point your client at http://{}/opencode/go/v1",
        cli.listen,
    );

    if let Err(err) = server::serve(&cli.listen, app.router()).await {
        exit(&format!("server error: {err}"), 1);
    }
}

/// Logging follows `RUST_LOG`, the usual convention for Rust services.
///
/// Timestamps are local time with the offset spelled out, to microseconds.
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG));

    // `OffsetTime` settles on the offset once, here at start-up. `LocalTime`
    // would re-derive it for every event, which cannot work in a threaded
    // process — and would then drop the timestamp from every line.
    let offset = UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC);
    let timer = OffsetTime::new(
        offset,
        format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:6][offset_hour sign:mandatory]:[offset_minute]"
        ),
    );

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_timer(timer)
        .init();
}

fn exit(message: &str, code: i32) -> ! {
    eprintln!("opencode-proxy: {message}");
    std::process::exit(code);
}
