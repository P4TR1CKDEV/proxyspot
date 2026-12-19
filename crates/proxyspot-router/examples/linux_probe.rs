//! Exercise the real packet engine in an isolated CI network namespace.
#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use parking_lot::RwLock;
    use proxyspot_core::{parse_proxy_spec, RoutingConfig};
    use proxyspot_gateway::{DeviceTable, FakeIpPool};
    use proxyspot_router::TransparentProxyEngine;
    use std::sync::{atomic::AtomicBool, Arc};

    let engine = TransparentProxyEngine::new(
        Arc::new(RwLock::new(RoutingConfig::default())),
        Arc::new(RwLock::new(parse_proxy_spec("http://127.0.0.1:38888"))),
        DeviceTable::new(),
        FakeIpPool::new(),
        Arc::new(AtomicBool::new(false)),
    );
    let (_stop, rx) = tokio::sync::watch::channel(false);
    let bridge = engine.prepare(rx.clone()).await?;
    engine.run(bridge, rx).await
}

#[cfg(not(target_os = "linux"))]
fn main() {}
