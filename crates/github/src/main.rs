use ws_github::{config::Config, router, Github, Integration, Workspaces};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env = |name: &str| std::env::var(name).ok();
    let path = env("GITHUB_CONFIG").unwrap_or_else(|| "./github.config.json".into());
    let json = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read GitHub config {path}: {e}"))?;
    let config = Config::parse(&json)?;
    let pem = config.app.private_key.resolve(&env)?.replace("\\n", "\n");
    let webhook_secret = config.app.webhook_secret.resolve(&env)?;
    let github = Github::new("https://api.github.com", config.app.id, &pem)?;
    let workspaces = Workspaces::new(
        &env("WORKSPACES_URL").unwrap_or_else(|| "http://127.0.0.1:8080".into()),
        env("WORKSPACES_API_TOKEN"),
    )?;
    let address: std::net::SocketAddr = format!(
        "{}:{}",
        env("GITHUB_HOST").unwrap_or_else(|| "127.0.0.1".into()),
        env("GITHUB_PORT").unwrap_or_else(|| "8090".into())
    )
    .parse()
    .map_err(|_| "GITHUB_HOST:GITHUB_PORT must be a valid socket address")?;
    let listener = tokio::net::TcpListener::bind(address).await?;
    eprintln!("GitHub integration listening on {}", listener.local_addr()?);
    axum::serve(
        listener,
        router(Integration {
            config,
            github,
            workspaces,
            webhook_secret,
        }),
    )
    .with_graceful_shutdown(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            eprintln!("GitHub integration shutdown signal failed: {error}");
        }
    })
    .await?;
    Ok(())
}
