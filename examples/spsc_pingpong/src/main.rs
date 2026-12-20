//! Ping-pong between two SPDK threads over bounded SPSC channels.
//!
//! The worker passes one sender through a setup channel. Both sides drop
//! their endpoints and await `spsc::done()` during shutdown.

use ironspdk::{SpdkApp, SpdkThread, spsc};
use log::{error, info};

const CHAN_CAP: usize = 4;
const ROUNDS: u64 = 16;

fn main() {
    env_logger::init();

    let mut app = SpdkApp::new("spsc_pingpong");
    app.on_start(start);
    app.on_shutdown(|| {
        info!("spsc_pingpong is shutting down");
    });
    if let Err(err) = app.run() {
        error!("SPDK error: {}", err);
    }
}

fn start() {
    let app_thread = SpdkThread::current();
    let worker = SpdkThread::new("pingpong_worker");

    let (tx_pong, rx_pong) = spsc::channel::<u64>(CHAN_CAP);
    let (tx_setup, rx_setup) = spsc::channel::<spsc::Sender<u64>>(1);

    SpdkThread::spawn_local(async move {
        let mut rx_setup = rx_setup;
        let mut tx_ping = match rx_setup.recv().await {
            Some(tx) => tx,
            None => {
                error!("app: setup channel closed before setup");
                return;
            }
        };
        drop(rx_setup);

        let mut rx_pong = rx_pong;
        for i in 0..ROUNDS {
            info!("app: ping {}", i);
            if let Err(err) = tx_ping.send(i).await {
                error!("app: send failed: {}", err);
                break;
            }
            match rx_pong.recv().await {
                Some(pong) => info!("app: pong {}", pong),
                None => {
                    error!("app: pong channel closed early");
                    break;
                }
            }
        }

        drop(tx_ping);
        drop(rx_pong);
        spsc::done().await;
        info!("app: channels closed");
    });

    worker.spawn(move || async move {
        let (tx_ping, mut rx_ping) = spsc::channel::<u64>(CHAN_CAP);
        let mut tx_setup = tx_setup;
        if let Err(err) = tx_setup.send(tx_ping).await {
            error!("worker: setup failed: {}", err);
            return;
        }
        drop(tx_setup);

        let mut tx_pong = tx_pong;
        while let Some(ping) = rx_ping.recv().await {
            info!("worker: ping {} -> pong", ping);
            if let Err(err) = tx_pong.send(ping).await {
                error!("worker: send failed: {}", err);
                break;
            }
        }

        drop(rx_ping);
        drop(tx_pong);
        spsc::done().await;
        info!("worker: channels closed");
        SpdkThread::current().request_exit();
    });

    info!("spsc_pingpong started on app thread #{}", app_thread.id());
}
