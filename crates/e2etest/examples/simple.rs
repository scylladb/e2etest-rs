/*
 * Copyright 2026-present ScyllaDB
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Minimal example of using e2etest framework to run tests in unshare environment.
//!
//! It doesn't automatically test the framework itself, but it can be used to test the framework
//! manually and review tracing logs.

use axum::Router;
use axum::extract::Path;
use axum::routing::get;
use e2etest::Config;
use e2etest::ConfigInUnshare;
use reqwest::Client;
use std::env;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time;
use tracing::error;
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt;
use tracing_subscriber::prelude::*;

struct Permanent;

struct Fixture {
    client: Client,
    url: String,
    server: JoinHandle<()>,
}

const MOCK_OPERATION_DURATION: Duration = Duration::from_secs(1);

impl e2etest::Fixture for Fixture {
    async fn setup(_setup: &mut impl e2etest::Setup) -> Option<Self> {
        info!("Creating http router");
        let app = Router::new().route(
            "/add-one/{num}",
            get(|Path(num): Path<usize>| async move {
                time::sleep(MOCK_OPERATION_DURATION).await;
                format!("result: {}", num + 1)
            }),
        );
        info!("Starting tcp listener");
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .inspect_err(|err| error!("Failed to bind to address: {err}"))
            .ok()?;
        let addr = listener
            .local_addr()
            .inspect_err(|err| error!("Failed to get local address: {err}"))
            .ok()?;
        info!("Server starting at http://{addr}");
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .inspect_err(|err| error!("Failed to run server: {err}"))
                .expect("Failed to run server");
        });
        let client = Client::new();
        let url = format!("http://{}", addr);
        Some(Fixture {
            client,
            url,
            server,
        })
    }

    async fn teardown(self) {
        // Let's just abort the server task, waiting for it to finish
        // ought to be done in e2etest framework, we want to test it here.
        self.server.abort();
    }
}

#[e2etest::test]
async fn exclusive1(fixture: Arc<Fixture>) {
    let result = fixture
        .client
        .get(format!("{url}/add-one/1", url = fixture.url))
        .send()
        .await
        .expect("Failed to send request")
        .text()
        .await
        .expect("Failed to read response");
    info!("result: {result}");
    assert_eq!(result, "result: 2");
}

#[e2etest::test]
async fn exclusive2(fixture: Arc<Fixture>) {
    let result = fixture
        .client
        .get(format!("{url}/add-one/2", url = fixture.url))
        .send()
        .await
        .expect("Failed to send request")
        .text()
        .await
        .expect("Failed to read response");
    info!("result: {result}");
    assert_eq!(result, "result: 3");
}

e2etest::group!(name = shared, fixtures = (Fixture));

#[e2etest::test(group = shared)]
async fn shared1(fixture: Arc<Fixture>) {
    let result = fixture
        .client
        .get(format!("{url}/add-one/3", url = fixture.url))
        .send()
        .await
        .expect("Failed to send request")
        .text()
        .await
        .expect("Failed to read response");
    info!("result: {result}");
    assert_eq!(result, "result: 4");
}

#[e2etest::test(group = shared)]
async fn shared2(fixture: Arc<Fixture>) {
    let result = fixture
        .client
        .get(format!("{url}/add-one/4", url = fixture.url))
        .send()
        .await
        .expect("Failed to send request")
        .text()
        .await
        .expect("Failed to read response");
    info!("result: {result}");
    assert_eq!(result, "result: 5");
}

fn main() -> ExitCode {
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false))
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let filters = env::args().skip(1);
    if let Some(unshare_info) = e2etest::unshare_info() {
        let config = ConfigInUnshare::new(unshare_info)
            .with_permanent_fixture(Permanent)
            .with_concurrency(100);
        e2etest::run_in_unshare(config);
        return ExitCode::SUCCESS;
    };

    info!("group names: {:?}", e2etest::group_names());

    info!("test names: {:?}", e2etest::test_names());

    let config = Config::default().with_concurrency(100);
    let config = filters.fold(config, |config, filter| config.with_filter(filter));

    let stats = e2etest::run(config);
    info!("processes launched: {}", stats.processes_launched());
    if stats.is_success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
