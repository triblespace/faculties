//! Image-generation CLI; native operations and MCP live in the library.
fn main() -> anyhow::Result<()> {
    faculties::tls::install_default_provider();
    faculties::imagine::cli::run()
}
