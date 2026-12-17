use clap::Parser;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let cli = factory::cli::Cli::parse();
    match factory::cli::run(cli).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("factory: {e}");
            factory::cli::exit_for(&e)
        }
    }
}
