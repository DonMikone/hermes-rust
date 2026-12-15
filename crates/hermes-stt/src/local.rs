//! Local STT via transcribe.cpp v0.6.0 (`libtranscribe`, loaded with `libloading`) and the
//! `cohere-transcribe-2.0-nano` GGUF. Rust-own feature: installer, loader and `stt transcribe`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

pub const TRANSCRIBE_CPP_VERSION: &str = "0.6.0";
pub const MODEL_PREFIX: &str = "cohere-transcribe-2.0-nano-";
pub const DEFAULT_QUANT: &str = "Q8_0";
/// Name of the command provider written into `stt.providers`.
pub const PROVIDER_NAME: &str = "transcribe_cpp";

/// Selectable model quantization: name, exact byte size, SHA-256 (= HF LFS oid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quant {
    pub name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

pub const QUANTS: [Quant; 6] = [
    Quant {
        name: "Q4_K_M",
        size: 334_728_224,
        sha256: "96685bb54510d43e6cd7c729d02931a232466721cc4de3cec5d5d4f3438bcf81",
    },
    Quant {
        name: "Q5_K_M",
        size: 385_788_960,
        sha256: "b4777c482d026ef4f9b9df26692e41abf0a214cf4324ebbee86756e97c16286f",
    },
    Quant {
        name: "Q6_K",
        size: 420_820_000,
        sha256: "367ab6e7dabc0e9c439281fa65565fc47a81080bb8c7cbaafd754d6e8fd2ffaf",
    },
    Quant {
        name: "Q8_0",
        size: 527_797_280,
        sha256: "2afb16bce03e75f2c25aefc3dbc0eaba8734a98a6ddb3bba50147d6b6fcbcd89",
    },
    Quant {
        name: "F16",
        size: 941_902_880,
        sha256: "05349ae07c7278173f733ee443a6f8e094e13ed2172c63ff4ec7e652696011aa",
    },
    Quant {
        name: "BF16",
        size: 941_902_880,
        sha256: "990033e5cfc4c819748a7e639e7febd901fa07e29708828a89d638411eb814c8",
    },
];

/// Languages the model supports: (code, English name).
pub const SUPPORTED_LANGUAGES: [(&str, &str); 14] = [
    ("en", "English"),
    ("fr", "French"),
    ("de", "German"),
    ("it", "Italian"),
    ("es", "Spanish"),
    ("pt", "Portuguese"),
    ("el", "Greek"),
    ("nl", "Dutch"),
    ("pl", "Polish"),
    ("zh", "Chinese"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("vi", "Vietnamese"),
    ("ar", "Arabic"),
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("unknown STT quant '{0}'; valid values: Q4_K_M, Q5_K_M, Q6_K, Q8_0, F16, BF16")]
    UnknownQuant(String),
    #[error("local STT (transcribe.cpp) is not supported on {0}")]
    UnsupportedPlatform(String),
    #[error("SHA-256 mismatch for {file}: expected {expected}, got {actual}; download deleted")]
    ShaMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("download of {url} failed: {reason}")]
    Download { url: String, reason: String },
    #[error("{0} not found; run 'hermes-rs stt install'")]
    NotInstalled(String),
    #[error("ffmpeg: {0}")]
    Ffmpeg(String),
    #[error("transcribe.cpp: {0}")]
    Library(String),
    #[error(
        "local STT needs the glibc build of hermes-rs: this binary is statically linked (musl) and cannot load libtranscribe. Reinstall with: curl -fsSL https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.sh | HERMES_RS_LIBC=gnu sh"
    )]
    StaticBinary,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Look up a quant by name (exact, as written in `hermes_rs.stt.quant`).
pub fn quant(name: &str) -> Result<&'static Quant> {
    QUANTS
        .iter()
        .find(|q| q.name == name)
        .ok_or_else(|| Error::UnknownQuant(name.to_owned()))
}

/// Language hint for libtranscribe: one of the 14, else `None` (= auto-detect).
pub fn language_hint(language: &str) -> Option<&'static str> {
    let l = language.trim().to_lowercase();
    SUPPORTED_LANGUAGES
        .iter()
        .map(|(c, _)| *c)
        .find(|c| *c == l)
}

/// transcribe.cpp native package for a platform: (package name, SHA-256 of the tarball).
pub fn native_package(os: &str, arch: &str) -> Result<(&'static str, &'static str)> {
    Ok(match (os, arch) {
        ("linux", "x86_64") => (
            "linux-x86_64-cpu-vulkan",
            "6c5825c73f98f7413c66450fabb31e9c3213434f9491356aa78e09ea8964da6d",
        ),
        ("linux", "aarch64") => (
            "linux-aarch64-cpu-vulkan",
            "22f68478b923c78cb3a9bd2e7a014dc3f978397db81cffc379d47c53299184f4",
        ),
        ("macos", "aarch64") => (
            "macos-arm64-metal",
            "fd0449374270bf29e38669dbb503d9ab646b0ee6f04a6fff208f2e76c41bde2a",
        ),
        ("macos", "x86_64") => (
            "macos-x86_64-cpu",
            "0b5382a82b973c6d2bed58a6fb309af0eb863fc3296a220d5f548dc2c7c3967f",
        ),
        ("windows", "x86_64") => (
            "windows-x86_64-cpu-vulkan",
            "d30604227513b5b6545544940806379b5d4e2349efd47265d4db6611cdab453f",
        ),
        _ => return Err(Error::UnsupportedPlatform(format!("{os} {arch}"))),
    })
}

pub fn native_url(package: &str) -> String {
    format!(
        "https://github.com/handy-computer/transcribe.cpp/releases/download/v{TRANSCRIBE_CPP_VERSION}/transcribe-native-{TRANSCRIBE_CPP_VERSION}-{package}.tar.gz"
    )
}

pub fn model_url(q: &Quant) -> String {
    format!(
        "https://huggingface.co/handy-computer/cohere-transcribe-2.0-nano-gguf/resolve/main/{MODEL_PREFIX}{}.gguf",
        q.name
    )
}

/// `<home>/cache/stt`.
pub fn cache_dir(home: &Path) -> PathBuf {
    home.join("cache").join("stt")
}

pub fn model_path(home: &Path, q: &Quant) -> PathBuf {
    cache_dir(home).join(format!("{MODEL_PREFIX}{}.gguf", q.name))
}

pub fn library_path(home: &Path) -> PathBuf {
    cache_dir(home).join(format!(
        "{}transcribe{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ))
}

/// Config writes for the caller (dotted path → value); this crate never writes `config.yaml`.
pub fn config_changes(exe: &Path, q: &Quant, language: Option<&str>) -> Vec<(String, Value)> {
    let command = format!(
        "{} stt transcribe --input {{input_path}} --output {{output_path}} --language {{language}}",
        if cfg!(windows) {
            crate::template::list2cmdline(&exe.to_string_lossy())
        } else {
            crate::template::shlex_quote(&exe.to_string_lossy())
        }
    );
    let mut v = vec![
        ("hermes_rs.stt.quant".to_owned(), json!(q.name)),
        ("stt.provider".to_owned(), json!(PROVIDER_NAME)),
        (
            format!("stt.providers.{PROVIDER_NAME}"),
            json!({"type": "command", "command": command}),
        ),
    ];
    if let Some(l) = language {
        v.push(("stt.language".to_owned(), json!(l)));
    }
    v
}

/// Download progress: (file name, bytes done, total if known).
pub type Progress<'a> = &'a mut (dyn FnMut(&str, u64, Option<u64>) + Send);

/// Stream `url` into `<dir>/.<name>.part`, verify SHA-256, rename to `<dir>/<name>`. Mismatch deletes the part.
pub async fn download_verified(
    http: &reqwest::Client,
    url: &str,
    dir: &Path,
    name: &str,
    sha256: &str,
    progress: Progress<'_>,
) -> Result<PathBuf> {
    let fail = |reason: String| Error::Download {
        url: url.to_owned(),
        reason,
    };
    tokio::fs::create_dir_all(dir).await?;
    let part = dir.join(format!(".{name}.part"));
    let resp = http
        .get(url)
        .send()
        .await
        .map_err(|e| fail(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(fail(format!("HTTP {}", resp.status().as_u16())));
    }
    let total = resp.content_length();
    let mut file = tokio::fs::File::create(&part).await?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    let mut stream = resp.bytes_stream();
    let streamed: Result<()> = async {
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| fail(e.to_string()))?;
            hasher.update(&chunk);
            file.write_all(&chunk).await?;
            done += chunk.len() as u64;
            progress(name, done, total);
        }
        file.flush().await?;
        Ok(())
    }
    .await;
    drop(file);
    let actual = hermes_core::hex(&hasher.finalize());
    let res = streamed.and_then(|_| {
        if actual == sha256 {
            Ok(())
        } else {
            Err(Error::ShaMismatch {
                file: name.to_owned(),
                expected: sha256.to_owned(),
                actual,
            })
        }
    });
    if let Err(e) = res {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(e);
    }
    let dest = dir.join(name);
    tokio::fs::rename(&part, &dest).await?;
    Ok(dest)
}

fn sha256_file(p: &Path) -> std::io::Result<String> {
    let mut f = std::fs::File::open(p)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(hermes_core::hex(&h.finalize()));
        }
        h.update(&buf[..n]);
    }
}

/// Unpack a verified `.tar.gz` into `dir` (which must exist), stripping the archive's top-level
/// folder, via a staging dir + renames; same-named entries in `dir` are replaced.
pub fn extract_tgz(tarball: &Path, dir: &Path) -> Result<()> {
    let staging = tempfile::Builder::new()
        .prefix(".native-")
        .tempdir_in(dir)?;
    let mut archive =
        tar::Archive::new(flate2::read::GzDecoder::new(std::fs::File::open(tarball)?));
    for entry in archive.entries()? {
        let mut entry = entry?;
        let rel: PathBuf = entry.path()?.components().skip(1).collect();
        if rel.as_os_str().is_empty()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        let target = staging.path().join(&rel);
        if entry.header().entry_type().is_dir() {
            std::fs::create_dir_all(&target)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        entry.unpack(&target)?;
    }
    for e in std::fs::read_dir(staging.path())? {
        let e = e?;
        let dest = dir.join(e.file_name());
        if dest.is_dir() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::rename(e.path(), dest)?;
    }
    Ok(())
}

/// Sources an install pulls from; tests point these at a local server.
pub(crate) struct Sources {
    pub native: Option<(String, String)>,
    pub model_url: String,
    pub model_sha: String,
}

pub(crate) async fn install_from(
    home: &Path,
    q: &Quant,
    src: Sources,
    progress: Progress<'_>,
) -> Result<()> {
    let dir = cache_dir(home);
    tokio::fs::create_dir_all(&dir).await?;
    let http = reqwest::Client::builder()
        .user_agent(crate::cloud::USER_AGENT)
        .build()
        .map_err(|e| Error::Download {
            url: String::new(),
            reason: e.to_string(),
        })?;
    if let Some((url, sha)) = src.native {
        let marker = dir.join(".native.sha256");
        let current = std::fs::read_to_string(&marker).unwrap_or_default();
        if current.trim() != sha || !library_path(home).exists() {
            let tarball = download_verified(
                &http,
                &url,
                &dir,
                "transcribe-native.tar.gz",
                &sha,
                progress,
            )
            .await?;
            let (t, d) = (tarball.clone(), dir.clone());
            let extracted = tokio::task::spawn_blocking(move || extract_tgz(&t, &d))
                .await
                .map_err(|e| Error::Library(e.to_string()))?;
            let _ = std::fs::remove_file(&tarball);
            extracted?;
            std::fs::write(&marker, &sha)?;
        }
    }
    let model = model_path(home, q);
    let name = model.file_name().unwrap().to_string_lossy().into_owned();
    let have = {
        let (m, sha) = (model.clone(), src.model_sha.clone());
        tokio::task::spawn_blocking(move || m.exists() && sha256_file(&m).is_ok_and(|h| h == sha))
            .await
            .unwrap_or(false)
    };
    if !have {
        download_verified(&http, &src.model_url, &dir, &name, &src.model_sha, progress).await?;
    }
    for e in std::fs::read_dir(&dir)? {
        let p = e?.path();
        let f = p.file_name().unwrap_or_default().to_string_lossy();
        if f.starts_with(MODEL_PREFIX) && f.ends_with(".gguf") && *f != name {
            std::fs::remove_file(&p)?;
        }
    }
    Ok(())
}

/// Static musl binaries cannot `dlopen` (and libtranscribe is glibc-linked): fail early and clearly.
pub fn ensure_loadable_platform() -> Result<()> {
    if cfg!(all(
        target_os = "linux",
        target_env = "musl",
        target_feature = "crt-static"
    )) {
        return Err(Error::StaticBinary);
    }
    Ok(())
}

/// Load test: the installed library resolves with every symbol and ABI size this binding needs.
pub fn verify_library(path: &Path) -> Result<()> {
    Lib::load(path).map(drop)
}

/// `hermes-rs stt install`: native package for this platform + the GGUF for `quant`, verified and
/// placed in `<home>/cache/stt/`; other quants are deleted. Returns the config writes for the caller.
pub async fn install(
    home: &Path,
    quant_name: &str,
    language: Option<&str>,
    progress: Progress<'_>,
) -> Result<Vec<(String, Value)>> {
    ensure_loadable_platform()?;
    let q = quant(quant_name)?;
    let (pkg, sha) = native_package(std::env::consts::OS, std::env::consts::ARCH)?;
    let src = Sources {
        native: Some((native_url(pkg), sha.to_owned())),
        model_url: model_url(q),
        model_sha: q.sha256.to_owned(),
    };
    install_from(home, q, src, progress).await?;
    verify_library(&library_path(home))?;
    let exe = std::env::current_exe()?;
    Ok(config_changes(&exe, q, language))
}

// ---- FFI (include/transcribe.h @ v0.6.0) ------------------------------------

const ABI_RUN_PARAMS: c_int = 2;
const ABI_SESSION_LIMITS: c_int = 11;
const TRANSCRIBE_OK: c_int = 0;

#[repr(C)]
struct RunParams {
    struct_size: u64,
    task: c_int,
    timestamps: c_int,
    pnc: c_int,
    itn: c_int,
    diarize: c_int,
    language: *const c_char,
    target_language: *const c_char,
    keep_special_tags: bool,
    family: *const c_void,
    spec_k_drafts: i32,
    vocabulary: *const *const c_char,
    n_vocabulary: i32,
    prompt: *const c_char,
    prefix: *const c_char,
    transcript_style: c_int,
}

#[repr(C)]
struct SessionLimits {
    struct_size: u64,
    effective_n_ctx: i32,
    effective_max_audio_ms: i64,
    max_kv_bytes: i64,
}

type Session = c_void;
type LogCallback = unsafe extern "C" fn(c_int, *const c_char, *mut c_void);

/// Library + ggml diagnostics go to tracing (warnings and errors only) instead of raw stderr.
unsafe extern "C" fn log_to_tracing(level: c_int, msg: *const c_char, _: *mut c_void) {
    if level >= 2 && !msg.is_null() {
        // SAFETY: the library passes a NUL-terminated message valid for this call.
        let m = unsafe { CStr::from_ptr(msg) }.to_string_lossy();
        tracing::warn!(target: "transcribe_cpp", "{}", m.trim_end());
    }
}

struct Lib {
    status_string: unsafe extern "C" fn(c_int) -> *const c_char,
    init_backends: unsafe extern "C" fn(*const c_char) -> c_int,
    open: unsafe extern "C" fn(
        *const c_char,
        *const c_void,
        *const c_void,
        *mut *mut Session,
    ) -> c_int,
    close: unsafe extern "C" fn(*mut Session),
    run_params_init: unsafe extern "C" fn(*mut RunParams),
    run: unsafe extern "C" fn(*mut Session, *const f32, c_int, *const RunParams) -> c_int,
    full_text: unsafe extern "C" fn(*const Session) -> *const c_char,
    limits_init: unsafe extern "C" fn(*mut SessionLimits),
    get_limits: unsafe extern "C" fn(*const Session, *mut SessionLimits) -> c_int,
    _lib: libloading::Library,
}

impl Lib {
    fn load(path: &Path) -> Result<Self> {
        let err = |e: libloading::Error| Error::Library(format!("{}: {e}", path.display()));
        // Windows: resolve ggml*.dll next to transcribe.dll.
        #[cfg(windows)]
        let lib: libloading::Library = unsafe {
            libloading::os::windows::Library::load_with_flags(
                path,
                libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        }
        .map_err(err)?
        .into();
        #[cfg(not(windows))]
        // SAFETY: loading the pinned, hash-verified transcribe.cpp build; its initializers are benign.
        let lib = unsafe { libloading::Library::new(path) }.map_err(err)?;
        // SAFETY: symbol types transcribed from include/transcribe.h @ v0.6.0; struct sizes checked below.
        unsafe {
            let abi_size: libloading::Symbol<unsafe extern "C" fn(c_int) -> usize> =
                lib.get(b"transcribe_abi_struct_size").map_err(err)?;
            for (id, want, name) in [
                (
                    ABI_RUN_PARAMS,
                    size_of::<RunParams>(),
                    "transcribe_run_params",
                ),
                (
                    ABI_SESSION_LIMITS,
                    size_of::<SessionLimits>(),
                    "transcribe_session_limits",
                ),
            ] {
                let got = abi_size(id);
                if got != want {
                    return Err(Error::Library(format!(
                        "ABI mismatch for {name}: library {got} bytes, binding {want} bytes"
                    )));
                }
            }
            let log_set: libloading::Symbol<
                unsafe extern "C" fn(Option<LogCallback>, *mut c_void),
            > = lib.get(b"transcribe_log_set").map_err(err)?;
            log_set(Some(log_to_tracing), std::ptr::null_mut());
            Ok(Lib {
                status_string: *lib.get(b"transcribe_status_string").map_err(err)?,
                init_backends: *lib.get(b"transcribe_init_backends").map_err(err)?,
                open: *lib.get(b"transcribe_open").map_err(err)?,
                close: *lib.get(b"transcribe_close").map_err(err)?,
                run_params_init: *lib.get(b"transcribe_run_params_init").map_err(err)?,
                run: *lib.get(b"transcribe_run").map_err(err)?,
                full_text: *lib.get(b"transcribe_full_text").map_err(err)?,
                limits_init: *lib.get(b"transcribe_session_limits_init").map_err(err)?,
                get_limits: *lib.get(b"transcribe_session_get_limits").map_err(err)?,
                _lib: lib,
            })
        }
    }

    fn check(&self, what: &str, status: c_int) -> Result<()> {
        if status == TRANSCRIBE_OK {
            return Ok(());
        }
        // SAFETY: returns a static NUL-terminated string for any int.
        let msg = unsafe { CStr::from_ptr((self.status_string)(status)) }.to_string_lossy();
        Err(Error::Library(format!("{what} failed: {msg} ({status})")))
    }
}

/// Decode any input to 16 kHz mono f32le PCM via an ffmpeg pipe.
fn decode_pcm(input: &Path) -> Result<Vec<f32>> {
    let ffmpeg = crate::audio::find_binary("ffmpeg")
        .ok_or_else(|| Error::Ffmpeg("ffmpeg was not found".into()))?;
    let out = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(input)
        .args([
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-",
        ])
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(Error::Ffmpeg(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(out
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect())
}

/// Transcribe `input` with the installed model for `quant_name`; `language` outside the 14 → auto.
pub fn transcribe(home: &Path, input: &Path, language: &str, quant_name: &str) -> Result<String> {
    ensure_loadable_platform()?;
    let q = quant(quant_name)?;
    let model = model_path(home, q);
    if !model.exists() {
        return Err(Error::NotInstalled(format!(
            "STT model {}",
            model.display()
        )));
    }
    let lib_path = library_path(home);
    if !lib_path.exists() {
        return Err(Error::NotInstalled(format!(
            "transcribe.cpp library {}",
            lib_path.display()
        )));
    }
    let pcm = decode_pcm(input)?;
    if pcm.is_empty() {
        return Ok(String::new());
    }
    let lib = Lib::load(&lib_path)?;
    let cstr = |p: &Path| {
        CString::new(p.to_string_lossy().as_bytes()).map_err(|e| Error::Library(e.to_string()))
    };
    let (dir_c, model_c) = (cstr(&cache_dir(home))?, cstr(&model)?);
    let lang_c = language_hint(language).map(|l| CString::new(l).unwrap());
    // SAFETY: pointers outlive the calls; session is closed exactly once below.
    unsafe {
        lib.check("init_backends", (lib.init_backends)(dir_c.as_ptr()))?;
        let mut session: *mut Session = std::ptr::null_mut();
        lib.check(
            "open",
            (lib.open)(
                model_c.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                &mut session,
            ),
        )?;
        let result = (|| {
            let mut limits: SessionLimits = std::mem::zeroed();
            (lib.limits_init)(&mut limits);
            lib.check("session_get_limits", (lib.get_limits)(session, &mut limits))?;
            let mut params: RunParams = std::mem::zeroed();
            (lib.run_params_init)(&mut params);
            params.language = lang_c.as_ref().map_or(std::ptr::null(), |c| c.as_ptr());
            // Bounded families reject longer input; cut into windows at 90% of the session limit.
            // ponytail: fixed cuts, no silence alignment; a word on a seam may split.
            let window = match limits.effective_max_audio_ms {
                ms if ms > 0 => ((ms as usize * 16) * 9 / 10).max(16_000),
                _ => pcm.len(),
            };
            let mut texts = Vec::new();
            for chunk in pcm.chunks(window) {
                lib.check(
                    "run",
                    (lib.run)(session, chunk.as_ptr(), chunk.len() as c_int, &params),
                )?;
                let t = (lib.full_text)(session);
                if !t.is_null() {
                    let t = CStr::from_ptr(t).to_string_lossy().trim().to_owned();
                    if !t.is_empty() {
                        texts.push(t);
                    }
                }
            }
            Ok(texts.join(" "))
        })();
        (lib.close)(session);
        result
    }
}

/// `hermes-rs stt transcribe --input --output --language`, with the quant from `hermes_rs.stt.quant`.
pub fn transcribe_to_file(
    home: &Path,
    input: &Path,
    output: &Path,
    language: &str,
    quant_name: &str,
) -> Result<()> {
    let text = transcribe(home, input, language, quant_name)?;
    std::fs::write(output, text)?;
    Ok(())
}

/// `hermes_rs.stt.quant` from config, default `Q8_0`; unknown values are an error.
pub fn configured_quant(cfg: &hermes_core::Config) -> Result<&'static Quant> {
    quant(cfg.get_str("hermes_rs.stt.quant").unwrap_or(DEFAULT_QUANT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_library_rejects_non_library() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("libtranscribe.so");
        std::fs::write(&p, b"not a library").unwrap();
        match verify_library(&p) {
            Err(Error::Library(msg)) => assert!(msg.contains(&p.display().to_string()), "{msg}"),
            other => panic!("expected Library error, got {other:?}"),
        }
    }

    #[test]
    fn platform_package_mapping() {
        assert_eq!(
            native_package("linux", "x86_64").unwrap().0,
            "linux-x86_64-cpu-vulkan"
        );
        assert_eq!(
            native_package("linux", "aarch64").unwrap().0,
            "linux-aarch64-cpu-vulkan"
        );
        assert_eq!(
            native_package("macos", "aarch64").unwrap().0,
            "macos-arm64-metal"
        );
        assert_eq!(
            native_package("macos", "x86_64").unwrap().0,
            "macos-x86_64-cpu"
        );
        assert_eq!(
            native_package("windows", "x86_64").unwrap().0,
            "windows-x86_64-cpu-vulkan"
        );
        let e = native_package("windows", "aarch64").unwrap_err();
        assert_eq!(
            e.to_string(),
            "local STT (transcribe.cpp) is not supported on windows aarch64"
        );
        // 32-bit Pi, i686 and riscv64 release builds: no transcribe.cpp package.
        for (os, arch) in [
            ("linux", "arm"),
            ("linux", "x86"),
            ("linux", "riscv64"),
            ("windows", "x86"),
        ] {
            assert_eq!(
                native_package(os, arch).unwrap_err().to_string(),
                format!("local STT (transcribe.cpp) is not supported on {os} {arch}")
            );
        }
        assert_eq!(
            native_url("macos-arm64-metal"),
            "https://github.com/handy-computer/transcribe.cpp/releases/download/v0.6.0/transcribe-native-0.6.0-macos-arm64-metal.tar.gz"
        );
    }

    #[test]
    fn unknown_quant_lists_valid_values() {
        assert_eq!(
            quant("Q3").unwrap_err().to_string(),
            "unknown STT quant 'Q3'; valid values: Q4_K_M, Q5_K_M, Q6_K, Q8_0, F16, BF16"
        );
        assert_eq!(quant(DEFAULT_QUANT).unwrap().size, 527_797_280);
        let cfg = hermes_core::Config {
            tree: json!({"hermes_rs": {"stt": {"quant": "q8_0"}}}),
        };
        assert!(configured_quant(&cfg).is_err());
        assert_eq!(
            configured_quant(&hermes_core::Config::default())
                .unwrap()
                .name,
            "Q8_0"
        );
    }

    #[test]
    fn language_outside_supported_is_auto() {
        assert_eq!(language_hint("DE"), Some("de"));
        assert_eq!(language_hint("ru"), None);
        assert_eq!(language_hint(""), None);
        assert_eq!(language_hint("auto"), None);
    }

    #[test]
    fn missing_model_says_run_install() {
        let home = tempfile::tempdir().unwrap();
        let e = transcribe(home.path(), Path::new("x.wav"), "de", "Q8_0")
            .unwrap_err()
            .to_string();
        assert!(e.ends_with("run 'hermes-rs stt install'"), "{e}");
    }

    #[test]
    fn config_changes_are_a_command_provider() {
        let c = config_changes(
            Path::new("/opt/bin/hermes-rs"),
            quant("Q4_K_M").unwrap(),
            Some("de"),
        );
        assert_eq!(c[0], ("hermes_rs.stt.quant".into(), json!("Q4_K_M")));
        assert_eq!(c[1], ("stt.provider".into(), json!("transcribe_cpp")));
        assert_eq!(
            c[2].1["command"],
            "/opt/bin/hermes-rs stt transcribe --input {input_path} --output {output_path} --language {language}"
        );
        assert_eq!(c[3], ("stt.language".into(), json!("de")));
    }

    #[test]
    fn ffi_struct_layout_matches_header() {
        assert_eq!(size_of::<RunParams>(), 112);
        assert_eq!(size_of::<SessionLimits>(), 32);
    }

    async fn serve(routes: Vec<(&'static str, Vec<u8>)>) -> String {
        let mut app = axum::Router::new();
        for (path, body) in routes {
            app = app.route(path, axum::routing::get(move || async move { body }));
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        format!("http://{addr}")
    }

    fn sha(b: &[u8]) -> String {
        hermes_core::hex(&Sha256::digest(b))
    }

    #[tokio::test]
    async fn sha_mismatch_aborts_and_deletes_download() {
        let base = serve(vec![("/m.gguf", b"not the model".to_vec())]).await;
        let home = tempfile::tempdir().unwrap();
        let q = quant("Q4_K_M").unwrap();
        let src = Sources {
            native: None,
            model_url: format!("{base}/m.gguf"),
            model_sha: q.sha256.into(),
        };
        let e = install_from(home.path(), q, src, &mut |_, _, _| {})
            .await
            .unwrap_err();
        assert!(matches!(e, Error::ShaMismatch { .. }), "{e}");
        let left: Vec<_> = std::fs::read_dir(cache_dir(home.path())).unwrap().collect();
        assert!(left.is_empty(), "download not deleted: {left:?}");
    }

    #[tokio::test]
    async fn install_extracts_native_and_deletes_other_quants() {
        let mut tarball = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut tarball, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            for (name, body) in [
                ("pkg/contract.json", &b"{}"[..]),
                ("pkg/licenses/LICENSE", b"MIT"),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(body.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, name, body).unwrap();
            }
            b.into_inner().unwrap().finish().unwrap();
        }
        let model = b"gguf bytes".to_vec();
        let base = serve(vec![
            ("/n.tgz", tarball.clone()),
            ("/m.gguf", model.clone()),
        ])
        .await;
        let home = tempfile::tempdir().unwrap();
        let dir = cache_dir(home.path());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{MODEL_PREFIX}Q8_0.gguf")), b"old").unwrap();
        std::fs::write(dir.join("unrelated.gguf"), b"keep").unwrap();
        let q = quant("Q4_K_M").unwrap();
        let src = Sources {
            native: Some((format!("{base}/n.tgz"), sha(&tarball))),
            model_url: format!("{base}/m.gguf"),
            model_sha: sha(&model),
        };
        let mut calls = 0;
        install_from(home.path(), q, src, &mut |_, _, _| calls += 1)
            .await
            .unwrap();
        assert!(calls > 0);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                ".native.sha256",
                "cohere-transcribe-2.0-nano-Q4_K_M.gguf",
                "contract.json",
                "licenses",
                "unrelated.gguf"
            ]
        );
        assert_eq!(std::fs::read(dir.join("licenses/LICENSE")).unwrap(), b"MIT");
    }
}
