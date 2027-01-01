// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.
//! What one cluster can leave in the memory for good.

use serde_json::{Value, json};

use super::{tests::*, *};
use crate::search::{self, Search};

async fn write_from(engine: &Engine, cluster: &str, stream: &str, record: Value) -> bool {
    let body = json!([record]).to_string();
    let (chunk, _) = record::parse(body.as_bytes(), now(), None).unwrap();
    let stream = stream.to_string();
    let data = Data::Logs { stream, chunk };
    match engine.write(cluster, "o".into(), data).await {
        Ok(_) => true,
        Err(Unwritten::Full(_)) => false,
        Err(Unwritten::Failed(message)) => panic!("{message}"),
    }
}

async fn describe(engine: &Engine, cluster: &str, metrics: &[(String, String)]) {
    let describe = |chunk: metrics::Chunk, (name, help): &(String, String)| {
        chunk.describe_for_test(name, help)
    };
    let chunk = metrics.iter().fold(metrics::Chunk::default(), describe);
    let body = metrics::encode_for_test(&chunk);
    let chunk = metrics::parse(&body).unwrap();
    let data = Data::Metrics { chunk, body };
    engine.write(cluster, "o".into(), data).await.unwrap();
}

/// Short enough to fill the share of a cluster with few records.
fn many_fields(n: usize) -> Value {
    let fields = (0..1000).map(|field| (format!("{n}_{field}_{}", "x".repeat(200)), json!(1)));
    Value::Object(fields.collect())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cluster_cannot_use_up_all_streams() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    let mut streams = 0;
    for (start, is_flushed) in [(0, true), (1000, false)] {
        let engine = Engine::open(config.clone()).await.unwrap();
        for n in start..start + 1000 {
            if !write_from(&engine, "a", &format!("s{n}"), many_fields(n)).await {
                break;
            }
            streams += 1;
        }
        // also those of before the restart count
        assert!((5..40).contains(&streams), "{streams}");
        assert!(write_from(&engine, "b", &format!("b{start}"), json!({ "log": "x" })).await);
        // what has no name of its own is still found
        assert!(write_from(&engine, "a", "s0", json!({ "late": "x1", "log": "x2" })).await);
        let logs = engine.log_stream("o", "s0").unwrap();
        for text in ["late=x1", "x2"] {
            assert!(search::notice(&logs, text).is_none());
            let found = Search::new(&logs, text, 0, i64::MAX)
                .count(None, None)
                .await;
            let expected = if is_flushed { 1 } else { 2 };
            assert_eq!(found.unwrap().values().sum::<u64>(), expected, "{text}");
        }
        if is_flushed {
            engine.flush(&mut None).await.unwrap();
        }
        stop(engine).await;
    }
    // once the records are too old, others have room
    config.max_age = Some(Duration::ZERO);
    let engine = Engine::open(config).await.unwrap();
    engine.flush(&mut None).await.unwrap();
    engine.tidy().await.unwrap();
    assert!(engine.logs("o").is_empty());
    assert!(!dir.path().join("logs/o").exists());
    assert!(write_from(&engine, "a", "new", many_fields(0)).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restart_forgets_empty_streams() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config(dir.path());
    let engine = Engine::open(config.clone()).await.unwrap();
    write(&engine, json!([log(1)])).await;
    write_metric(&engine, 0..3).await;
    engine.flush(&mut None).await.unwrap();
    write_from(
        &engine,
        "",
        "young",
        json!({ "_timestamp": now(), "log": "x" }),
    )
    .await;
    stop(engine).await;
    config.max_age = Some(Duration::from_secs(3600));
    for _ in 0..2 {
        let engine = Engine::open(config.clone()).await.unwrap();
        engine.flush(&mut None).await.unwrap();
        engine.tidy().await.unwrap();
        assert_eq!(engine.orgs(), ["default", "o"]);
        assert!(engine.log_stream("o", "s").is_none() && engine.metrics("o").is_none());
        assert!(engine.log_stream("o", "young").is_some());
        stop(engine).await;
    }
    assert!(!dir.path().join("metrics/o").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cluster_cannot_change_the_descriptions_of_another() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(config(dir.path())).await.unwrap();
    let pair = |name: &str, help: &str| (name.to_string(), help.to_string());
    describe(&engine, "b", &[pair("up", "from b"), pair("same", "text")]).await;
    describe(&engine, "a", &[pair("up", "from a"), pair("same", "text")]).await;
    let long = "x".repeat(5000);
    describe(&engine, "a", &[pair(&long, "x"), pair("long", &long)]).await;
    for round in 0..5 {
        let many = (0..10_000).map(|n| pair(&format!("m{round}_{n}"), "text"));
        describe(&engine, "a", &many.collect::<Vec<_>>()).await;
    }
    // what becomes shorter makes room again
    for round in 0..3000 {
        let help = if round % 2 == 0 { &long[..1000] } else { "" };
        describe(&engine, "c", &[pair("up", help)]).await;
    }
    describe(
        &engine,
        "b",
        &[pair("up", "new from b"), pair("other", "text")],
    )
    .await;
    describe(
        &engine,
        "c",
        &[pair("up", "from a"), pair("other", "from c")],
    )
    .await;
    describe(&engine, "a", &[pair("same", "new")]).await;
    let check = |engine: &Engine| {
        let metrics = engine.metrics("o").unwrap();
        let descriptions = metrics.descriptions();
        let helps = |name: &str| {
            let all = descriptions[name].iter();
            all.map(|d| d.help.clone()).collect::<Vec<_>>()
        };
        assert_eq!(helps("up"), ["from a", "new from b"]);
        assert_eq!(helps("same"), ["new", "text"]);
        assert_eq!(helps("other"), ["text", "from c"]);
        assert!(helps("long")[0].len() < 2000 && !descriptions.contains_key(&long));
        assert!((3000..10_000).contains(&descriptions.len()));
    };
    check(&engine);
    stop(engine).await;
    let engine = Engine::open(config(dir.path())).await.unwrap();
    check(&engine);
    // also without a sample, the log does not stay
    assert!(engine.wal_bytes.load(Ordering::Relaxed) > 0);
    engine.flush(&mut None).await.unwrap();
    assert_eq!(engine.wal_bytes.load(Ordering::Relaxed), 0);
    write_metric(&engine, 0..3).await;
    engine.flush(&mut None).await.unwrap();
    stop(engine).await;
    check(&Engine::open(config(dir.path())).await.unwrap());
}
