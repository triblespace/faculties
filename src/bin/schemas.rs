use anyhow::Result;

use faculties::schema_catalog::cli::{execute, SPEC};

fn main() -> Result<()> {
    faculties::tls::install_default_provider();
    faculties::cli::run(&SPEC, execute)
}
