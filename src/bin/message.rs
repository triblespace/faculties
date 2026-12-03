use anyhow::Result;

fn main() -> Result<()> {
    faculties::tls::install_default_provider();
    faculties::message::cli::run()
}
