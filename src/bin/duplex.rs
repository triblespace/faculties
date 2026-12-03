fn main() -> anyhow::Result<()> {
    faculties::tls::install_default_provider();
    faculties::duplex::cli::main()
}
