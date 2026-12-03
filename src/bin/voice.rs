//! Voice CLI; synthesis, policy, and explicit host playback live in the library.
fn main() -> anyhow::Result<()> {
    faculties::tls::install_default_provider();
    faculties::voice::cli::run()
}
