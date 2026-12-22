// SPDX-License-Identifier: MIT OR Apache-2.0

use std::time::{Duration, Instant};

use bitcoin::blockdata::constants::genesis_block;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::Network;
use esplora_client::{Builder, EsploraTx};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;

const REQUESTS: usize = 32;
const WARMUP_BATCHES: usize = 5;
const SAMPLES: usize = 31;
const TOTAL_REQUESTS: usize = 1 + (WARMUP_BATCHES + SAMPLES) * REQUESTS;
const TIMEOUT: Duration = Duration::from_secs(5);

fn main() {
    // Keep the fixture running while the blocking client occupies this thread.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let block = genesis_block(Network::Bitcoin);
    let tx = &block.txdata[0];
    let input = &tx.input[0];
    let output = &tx.output[0];
    let script = &output.script_pubkey;
    let txid = tx.compute_txid();
    let history = serde_json::json!([{
        "txid": txid,
        "version": tx.version,
        "locktime": tx.lock_time,
        "vin": [{
            "txid": input.previous_output.txid,
            "vout": input.previous_output.vout,
            "prevout": null,
            "scriptsig": input.script_sig,
            "witness": input.witness,
            "sequence": input.sequence,
            "is_coinbase": true,
        }],
        "vout": [{ "scriptpubkey": script, "value": output.value.to_sat() }],
        "size": bitcoin::consensus::serialize(tx).len(),
        "weight": tx.weight(),
        "fee": 0,
        "status": { "confirmed": true, "block_height": 0, "block_time": block.header.time },
    }])
    .to_string();
    let hash = sha256::Hash::hash(script.as_bytes());
    let request_line = format!("GET /scripthash/{hash:x}/txs HTTP/1.1\r\n");
    let response = format!(
        "HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{history}",
        history.len()
    );
    println!(
        "{REQUESTS} requests per batch, {WARMUP_BATCHES} warm-up batches, {SAMPLES} measured batches, {} response bytes",
        history.len()
    );

    let check = |txs: Vec<EsploraTx>| {
        assert_eq!(txs.len(), 1);
        assert_eq!(txs[0].txid, txid);
    };

    let (builder, server) = start_server(&runtime, &request_line, &response);
    let client = builder.build_blocking();
    check(client.get_scripthash_txs(script, None).unwrap());
    measure(&runtime, server, "blocking sequential", None, || {
        for _ in 0..REQUESTS {
            check(client.get_scripthash_txs(script, None).unwrap());
        }
    });

    let (builder, server) = start_server(&runtime, &request_line, &response);
    let client = builder.build_async().unwrap();
    check(
        runtime
            .block_on(client.get_scripthash_txs(script, None))
            .unwrap(),
    );
    measure(&runtime, server, "async sequential", Some(1), || {
        runtime.block_on(async {
            for _ in 0..REQUESTS {
                check(client.get_scripthash_txs(script, None).await.unwrap());
            }
        });
    });

    let (builder, server) = start_server(&runtime, &request_line, &response);
    let client = builder.build_async().unwrap();
    // Prime the pool so concurrent calls share an existing connection.
    check(
        runtime
            .block_on(client.get_scripthash_txs(script, None))
            .unwrap(),
    );
    measure(&runtime, server, "async concurrent (4)", Some(1), || {
        runtime.block_on(async {
            for _ in 0..REQUESTS / 4 {
                let get = || client.get_scripthash_txs(script, None);
                let (a, b, c, d) = tokio::join!(get(), get(), get(), get());
                for history in [a, b, c, d] {
                    check(history.unwrap());
                }
            }
        });
    });
}

fn measure(
    runtime: &Runtime,
    server: tokio::task::JoinHandle<usize>,
    label: &str,
    expected_connections: Option<usize>,
    mut batch: impl FnMut(),
) {
    for _ in 0..WARMUP_BATCHES {
        batch();
    }

    let mut samples = [Duration::ZERO; SAMPLES];
    for sample in &mut samples {
        let start = Instant::now();
        batch();
        *sample = start.elapsed();
    }
    let connections = runtime
        .block_on(async { tokio::time::timeout(TIMEOUT, server).await })
        .expect("fixture did not receive all requests")
        .expect("fixture failed");
    if let Some(expected) = expected_connections {
        assert_eq!(
            connections, expected,
            "{label}: unexpected TCP connection count"
        );
    }

    samples.sort_unstable();
    let median = samples[SAMPLES / 2].as_secs_f64();
    println!(
        "{label}: {:.3} ms/batch, {:.0} requests/s (batch range {:.3}–{:.3} ms)",
        median * 1e3,
        REQUESTS as f64 / median,
        samples[0].as_secs_f64() * 1e3,
        samples[SAMPLES - 1].as_secs_f64() * 1e3,
    );
    println!("  TCP connections including priming and warm-up: {connections}");
}

fn start_server(
    runtime: &Runtime,
    request_line: &str,
    response: &str,
) -> (Builder, tokio::task::JoinHandle<usize>) {
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let server = runtime.spawn(serve(
        listener,
        request_line.to_owned(),
        response.to_owned(),
    ));
    let builder = Builder::new(&format!("http://{address}"))
        .timeout(TIMEOUT)
        .max_retries(0)
        .max_connections(1);
    (builder, server)
}

// Serving one socket at a time works because blocking requests are sequential
// and both async cases share a single warmed connection per case.
async fn serve(listener: TcpListener, request_line: String, response: String) -> usize {
    let mut remaining = TOTAL_REQUESTS;
    let mut connections = 0;
    let mut line = String::new();
    while remaining != 0 {
        let (socket, _) = listener.accept().await.unwrap();
        socket.set_nodelay(true).unwrap();
        connections += 1;
        let mut socket = BufReader::new(socket);
        while remaining != 0 {
            line.clear();
            if socket.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            assert_eq!(line, request_line);
            loop {
                line.clear();
                assert_ne!(
                    socket.read_line(&mut line).await.unwrap(),
                    0,
                    "incomplete headers"
                );
                if line == "\r\n" {
                    break;
                }
            }
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
            remaining -= 1;
        }
    }
    connections
}
