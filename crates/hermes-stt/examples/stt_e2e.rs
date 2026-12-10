//! Manual end-to-end check (downloads ~335 MB): install Q4_K_M into a temp home and transcribe a file.
//! `STT_E2E_HOME` reuses an install dir. `cargo run -p hermes-stt --example stt_e2e -- <audio> [language]`

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let input = std::path::PathBuf::from(args.next().expect("usage: stt_e2e <audio> [language]"));
    let language = args.next().unwrap_or_else(|| "de".into());
    let tmp = tempfile::tempdir().unwrap();
    let home =
        std::env::var_os("STT_E2E_HOME").map_or_else(|| tmp.path().to_path_buf(), Into::into);
    let changes =
        hermes_stt::local::install(home.as_path(), "Q4_K_M", Some(&language), &mut |_, _, _| {})
            .await
            .expect("install");
    println!("config changes: {changes:?}");
    let out = home.as_path().join("t.txt");
    hermes_stt::local::transcribe_to_file(home.as_path(), &input, &out, &language, "Q4_K_M")
        .expect("transcribe");
    println!("transcript: {}", std::fs::read_to_string(out).unwrap());
}
