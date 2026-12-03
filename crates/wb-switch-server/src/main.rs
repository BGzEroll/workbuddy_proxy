mod api;
mod proxy;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()?
            .get("http://127.0.0.1:8080/health")
            .send()
            .await?
            .error_for_status()?;
        return Ok(());
    }

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", 8080)).await?;
    println!("WorkBuddy Proxy · http://{}", listener.local_addr()?);
    proxy::serve(listener, shutdown()).await
}

async fn shutdown() {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("register SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate.recv() => {},
    }
}
