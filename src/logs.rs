//! The console and the log files (`logs.txt`, and `anonymized-logs.txt` for bug reports), set up once at start.

use manax_library::logging::{LogName, log_files};
use std::io;
use std::path::Path;

use tracing::Subscriber;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::storage;

/// Days of log files kept.
const RETAINED_DAYS: usize = 7;

/// Logs to the console and the log files, and logs panics. Without log files (the folder cannot be written), the
/// console only.
pub fn init() {
    let folder = storage::log_folder();
    let (files, failure) = match files(&folder) {
        Ok(files) => (Some(files), None),
        Err(error) => (None, Some(error)),
    };
    let console = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_filter(console))
        .with(files)
        .init();
    log_panics();

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        os = std::env::consts::OS,
        data = %LogName::path(storage::data_folder().display().to_string()),
        "Manax client starting"
    );
    if let Some(error) = failure {
        tracing::error!(%error, folder = %LogName::path(folder.display().to_string()), "no log files");
    }
}

/// Info and above only, whatever `RUST_LOG` says: the HTTP crates name the server in their debug lines.
fn files<S>(folder: &Path) -> io::Result<impl Layer<S> + Send + Sync>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    Ok(log_files(folder, RETAINED_DAYS)?.with_filter(LevelFilter::INFO))
}

/// Panics go to the log files too, then to the usual hook (the console).
fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("(no message)");
        let location = info.location().map(ToString::to_string).unwrap_or_default();
        tracing::error!(message, location, "the client panicked");
        previous(info);
    }));
}

#[cfg(test)]
mod tests {
    use manax_library::api::{ApiError, ManaxApi};

    use super::*;

    fn read(folder: &Path, prefix: &str) -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().unwrap().to_str().unwrap().starts_with(prefix) {
                text += &std::fs::read_to_string(path).unwrap();
            }
        }
        text
    }

    #[test]
    fn a_failed_call_is_logged_without_the_server_address() {
        let folder = std::env::temp_dir().join(format!("manax-client-logs-test-{}", std::process::id()));
        let subscriber = tracing_subscriber::registry().with(files(&folder).unwrap());
        // With a single subscriber alive, tracing asks only that of the thread first to reach a log line whether anyone
        // wants it: another test's failed call, made meanwhile, would silence the line for this one too.
        let _second = tracing::Dispatch::new(tracing_subscriber::registry());
        // A port nothing listens on: the call cannot reach it.
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let api = ManaxApi::new(&address.to_string()).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tracing::subscriber::with_default(subscriber, || {
            let error = runtime.block_on(api.login("bob", "secret")).unwrap_err();
            assert!(matches!(error, ApiError::Unreachable), "{error:?}");
        });

        let plain = read(&folder, "logs.");
        let anonymized = read(&folder, "anonymized-logs.");
        std::fs::remove_dir_all(&folder).unwrap();
        for text in [&plain, &anonymized] {
            assert!(text.contains("call failed") && text.contains("method=POST"), "{text}");
            assert!(text.contains("path=/api/auth/login"), "{text}");
            assert!(
                !text.contains("127.0.0.1") && !text.contains(&address.to_string()),
                "{text}"
            );
        }
    }
}
