//! ONNX Runtime side: the core is loaded once from the cache, backends are tried
//! in order, each model gets one session.

use std::collections::HashSet;
use std::env::consts::{ARCH, OS};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ort::environment::Environment;
use ort::logging::LogLevel;
use ort::session::{Session, SessionInputValue};
use ort::value::TensorRef;

use super::artifacts::{self, Plugin, Remote};
use super::backend::{self, Backend, BackendChoice};
use super::{Input, ShapeRange, TensorData, fetch, tensorrt_profile_options};

/// Path of a verified auxiliary file, downloading it when needed.
pub fn ensure_file(spec: &Remote) -> Result<PathBuf, String> {
    fetch::ensure(spec)
}

/// One loaded model on the backend that accepted it.
pub struct Model {
    session: Session,
    backend: Backend,
}

impl Model {
    /// Load `spec` on the first working backend for `choice`. `validate` runs
    /// on each candidate, so a backend that loads but cannot run the model is
    /// rejected up front. An explicit backend that fails is an error; `auto`
    /// moves on with a note. `label` names the model in those messages. `shapes`
    /// bounds the model's dynamic inputs on backends that compile for a range.
    pub fn load(
        label: &str,
        spec: &'static Remote,
        choice: BackendChoice,
        shapes: &[ShapeRange],
        validate: impl Fn(&mut Self) -> Result<(), String>,
    ) -> Result<Self, String> {
        let nvidia = backend::nvidia_gpu_present();
        let attempts = backend::attempts(choice, OS, ARCH, nvidia)?;
        let path = fetch::ensure(spec)?;
        let env = environment()?;
        let mut last_error = String::new();
        for backend in attempts {
            let errors_before = RUNTIME_ERRORS.load(Ordering::Relaxed);
            let candidate =
                open(env, &path, backend, shapes).map(|session| Self { session, backend });
            let result = candidate.and_then(|mut model| validate(&mut model).map(|()| model));
            match result {
                Ok(model) => {
                    log_line!("{label}: using {} backend", backend.name());
                    let errors = RUNTIME_ERRORS.load(Ordering::Relaxed) - errors_before;
                    if errors > 0 {
                        notice!(
                            "note: {label}: {} backend logged {errors} errors while loading and may run partly on the CPU; --verbose shows them",
                            backend.name()
                        );
                    }
                    return Ok(model);
                }
                Err(e) => {
                    if choice == BackendChoice::Auto {
                        log_line!("note: {label}: {} backend unavailable: {e}", backend.name());
                    }
                    last_error = format!("{} backend: {e}", backend.name());
                }
            }
        }
        Err(last_error)
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// One forward pass; returns the named float output.
    pub fn run(&mut self, inputs: &[Input], output: &'static str) -> Result<Vec<f32>, String> {
        let mut run = || -> ort::Result<Vec<f32>> {
            let mut feed: Vec<(&str, SessionInputValue)> = Vec::with_capacity(inputs.len());
            for input in inputs {
                let shape = input.shape.clone();
                let value = match input.data {
                    TensorData::F32(data) => TensorRef::from_array_view((shape, data))?.into(),
                    TensorData::I64(data) => TensorRef::from_array_view((shape, data))?.into(),
                };
                feed.push((input.name, value));
            }
            // One inference at a time across all models: GPU backends keep
            // shared state per device, and each run already uses every CPU core.
            static RUN_TURN: Mutex<()> = Mutex::new(());
            let _turn = RUN_TURN.lock().unwrap_or_else(PoisonError::into_inner);
            let outputs = self.session.run(feed)?;
            let (_, values) = outputs[output].try_extract_tensor::<f32>()?;
            Ok(values.to_vec())
        };
        run().map_err(|e| e.to_string())
    }
}

fn environment() -> Result<&'static Environment, String> {
    static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
    ENV.get_or_init(|| {
        let core = artifacts::core(OS, ARCH).ok_or("no ONNX Runtime build for this platform")?;
        let dir = fetch::ensure_archive(core)?;
        let library = dir.join(core.files[0].name);
        ort::init_from(&library)
            .map_err(|e| e.to_string())?
            .with_logger(Arc::new(log_runtime_message))
            .build()
            .map_err(|e| e.to_string())
    })
    .as_ref()
    .map_err(|e| format!("ONNX Runtime: {e}"))
}

/// Errors the runtime has logged. Most are not returned to the caller: nodes a
/// backend cannot compile fall back to the CPU, with only these as a sign.
static RUNTIME_ERRORS: AtomicU64 = AtomicU64::new(0);

/// Often hundreds of lines per model, so `Model::load` sums them up in a note and
/// the lines themselves are for `--verbose`.
fn log_runtime_message(level: LogLevel, _: &str, _: &str, _: &str, message: &str) {
    if matches!(level, LogLevel::Error) {
        RUNTIME_ERRORS.fetch_add(1, Ordering::Relaxed);
    }
    if should_log_runtime_message(level, crate::progress::verbose()) {
        log_line!("onnxruntime: {message}");
    }
}

fn should_log_runtime_message(level: LogLevel, verbose: bool) -> bool {
    match level {
        LogLevel::Fatal => true,
        LogLevel::Error | LogLevel::Warning => verbose,
        LogLevel::Info | LogLevel::Verbose => false,
    }
}

fn open(
    env: &Environment,
    model: &Path,
    backend: Backend,
    shapes: &[ShapeRange],
) -> Result<Session, String> {
    match backend {
        Backend::Cpu => open_cpu(env, model).map_err(|e| e.to_string()),
        Backend::Webgpu | Backend::TensorrtRtx => {
            let plugin =
                artifacts::plugin(backend, OS, ARCH).ok_or("no plugin for this platform")?;
            let options = (backend == Backend::TensorrtRtx && !shapes.is_empty())
                .then(|| tensorrt_profile_options(plugin.ep_name, shapes));
            open_plugin(env, model, plugin, options.as_deref())
        }
    }
}

fn open_cpu(env: &Environment, model: &Path) -> ort::Result<Session> {
    Session::builder(env)?.commit_from_file(model)
}

fn open_plugin(
    env: &Environment,
    model: &Path,
    plugin: &Plugin,
    options: Option<&[(String, String)]>,
) -> Result<Session, String> {
    let dir = fetch::ensure_archive(plugin.archive)?;
    for archive in plugin.support {
        let support_dir = fetch::ensure_archive(archive)?;
        for file in archive.files {
            preload(&support_dir.join(file.name))?;
        }
    }
    for name in plugin.preload {
        preload(&dir.join(name))?;
    }
    register_once(env, plugin, &dir)?;
    let ep_devices = || {
        env.devices()
            .filter(|device| device.ep().is_ok_and(|ep| ep == plugin.ep_name))
    };
    if ep_devices().next().is_none() {
        return Err("no compatible device".into());
    }
    let session = || -> ort::Result<Session> {
        Session::builder(env)?
            .with_devices(ep_devices(), options)?
            .commit_from_file(model)
    };
    session().map_err(|e| e.to_string())
}

/// Each model opens its own session, but a plugin registers once per process.
fn register_once(env: &Environment, plugin: &Plugin, dir: &Path) -> Result<(), String> {
    static REGISTERED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut registered = REGISTERED.lock().unwrap_or_else(PoisonError::into_inner);
    let registered = registered.get_or_insert_default();
    if !registered.contains(plugin.ep_name) {
        env.register_ep_library(plugin.ep_name, dir.join(plugin.library))
            .map_err(|e| e.to_string())?;
        registered.insert(plugin.ep_name);
    }
    Ok(())
}

/// Load a library by absolute path and keep it loaded, so dependents resolve to
/// this copy and not to one on the system search path.
fn preload(path: &Path) -> Result<(), String> {
    // SAFETY: the file's SHA-256 was verified against the pinned value just
    // before this call; its initializers are from the pinned release.
    let library = unsafe { libloading::Library::new(path) }
        .map_err(|e| format!("{}: {e}", path.display()))?;
    std::mem::forget(library);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_messages_stay_quiet_without_verbose() {
        assert!(!should_log_runtime_message(LogLevel::Error, false));
        assert!(!should_log_runtime_message(LogLevel::Warning, false));
        assert!(should_log_runtime_message(LogLevel::Fatal, false));
        assert!(should_log_runtime_message(LogLevel::Error, true));
        assert!(!should_log_runtime_message(LogLevel::Info, true));
    }
}
