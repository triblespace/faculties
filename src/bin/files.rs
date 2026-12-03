use anyhow::Result;

use faculties::files::cli::{execute, SPEC};

fn main() -> Result<()> {
    faculties::tls::install_default_provider();
    faculties::cli::run(&SPEC, execute)
}
