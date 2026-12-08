//! Entry point of the collector: `tcm-scraper`.

#[tokio::main]
async fn main() {
    // Both reqwest and fantoccini pull rustls, which can enable more than one crypto provider.
    // Install one explicitly so TLS never panics with "Could not automatically determine the
    // process-level CryptoProvider".
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    std::process::exit(tcm_drug_scraper::cli::main().await);
}
