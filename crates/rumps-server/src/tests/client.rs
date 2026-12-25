use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use rumps_types::{DataStatus, Increment, Key, Scan, Subscript, Value, key};
use tokio::net::TcpListener;

use crate::AppState;
use crate::auth::{BearerSource, Method, Provider, Validator};
use crate::client::{self, Client};
use crate::config::Config;
use crate::session::Manager;
use crate::transaction::Store;

async fn serve_with(v: Arc<dyn Validator>) -> String {
    let state = AppState {
        db: rumps_storage::Database::in_memory().await.unwrap(),
        config: Config::default(),
        sessions: Arc::new(Manager::new().await.unwrap()),
        txns: Arc::new(Store::new()),
        validator: v,
    };
    let router = state.into_router();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    format!("http://{addr}")
}

async fn serve() -> String {
    serve_with(Method::None.try_into().unwrap()).await
}

async fn serve_auth(tok: &str) -> String {
    let src = BearerSource::UnsafeLiteral(tok.to_owned());
    serve_with(Method::Bearer(src).try_into().unwrap()).await
}

#[tokio::test]
async fn connect_and_close() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    c.close().await.unwrap();
}

#[tokio::test]
async fn builder_connect_and_close() {
    let url = serve().await;
    let c = Client::builder().url(&url).connect().await.unwrap();
    c.close().await.unwrap();
}

#[tokio::test]
async fn builder_with_auth() {
    let tok = "secret-tok";
    let url = serve_auth(tok).await;
    let provider: Arc<dyn Provider> =
        Method::Bearer(BearerSource::UnsafeLiteral(tok.into()))
            .try_into()
            .unwrap();
    let c = Client::builder()
        .url(&url)
        .auth(provider)
        .connect()
        .await
        .unwrap();
    c.close().await.unwrap();
}

#[tokio::test]
async fn drop_sends_session_end() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    drop(c);
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn cps_txn_commit() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    c.transaction(async |txn| {
        txn.set("DATA", &key![1], Value::String("hello".into()))
            .await?;
        let val = txn.get("DATA", &key![1]).await?;
        assert_eq!(val, Some(Value::String("hello".into())));
        Ok(())
    })
    .await
    .unwrap();

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, Some(Value::String("hello".into())));

    c.close().await.unwrap();
}

#[tokio::test]
async fn cps_txn_rollback_on_err() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let res: client::Result<()> = c
        .transaction(async |txn| {
            txn.set("DATA", &key![1], Value::String("doomed".into()))
                .await?;
            Err(client::Error::Server {
                status: reqwest::StatusCode::INTERNAL_SERVER_ERROR,
                message: "forced".into(),
            })
        })
        .await;
    assert!(res.is_err());

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn raii_txn_commit() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key!["a"], Value::Integer(42))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let val = c.get("DATA", &key!["a"]).await.unwrap();
    assert_eq!(val, Some(Value::Integer(42)));

    c.close().await.unwrap();
}

#[tokio::test]
async fn raii_txn_rollback() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key!["a"], Value::Integer(99))
        .await
        .unwrap();
    txn.rollback().await.unwrap();

    let val = c.get("DATA", &key!["a"]).await.unwrap();
    assert_eq!(val, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn raii_txn_drop_rolls_back() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    {
        let txn = c.txn().await.unwrap();
        txn.set("DATA", &key![1], Value::String("orphan".into()))
            .await
            .unwrap();
    }

    tokio::time::sleep(Duration::from_millis(50)).await;

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_builder_cps() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    c.build_txn()
        .timeout(5000)
        .begin(async |txn| {
            txn.set("DATA", &key![1], Value::Boolean(true)).await?;
            Ok(())
        })
        .await
        .unwrap();

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, Some(Value::Boolean(true)));

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_builder_raii() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.build_txn().timeout(5000).start().await.unwrap();
    txn.set("DATA", &key![1], Value::Integer(7)).await.unwrap();
    txn.commit().await.unwrap();

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, Some(Value::Integer(7)));

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_increment() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    let v = txn
        .increment("CTR", &key!["n"], Increment::from(5i64))
        .await
        .unwrap();
    assert_eq!(v, Value::Integer(5));

    let v = txn
        .increment("CTR", &key!["n"], Increment::from(3i64))
        .await
        .unwrap();
    assert_eq!(v, Value::Integer(8));
    txn.commit().await.unwrap();

    let val = c.get("CTR", &key!["n"]).await.unwrap();
    assert_eq!(val, Some(Value::Integer(8)));

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_kill() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::String("val".into()))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.kill("DATA", &key![1]).await.unwrap();
    txn.commit().await.unwrap();

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_data() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    let d = txn.data("DATA", &key![1]).await.unwrap();
    assert_eq!(d, DataStatus::NoData);

    txn.set("DATA", &key![1], Value::String("val".into()))
        .await
        .unwrap();
    let d = txn.data("DATA", &key![1]).await.unwrap();
    assert_eq!(d, DataStatus::HasValue);
    txn.rollback().await.unwrap();

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_order() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1, "a"], Value::Integer(1))
        .await
        .unwrap();
    txn.set("DATA", &key![1, "b"], Value::Integer(2))
        .await
        .unwrap();

    let first = txn.order("DATA", &key![1], None).await.unwrap();
    assert_eq!(first, Some(Subscript::String("a".into())));

    let second = txn
        .order("DATA", &key![1], Some(&Subscript::String("a".into())))
        .await
        .unwrap();
    assert_eq!(second, Some(Subscript::String("b".into())));

    let none = txn
        .order("DATA", &key![1], Some(&Subscript::String("b".into())))
        .await
        .unwrap();
    assert_eq!(none, None);
    txn.rollback().await.unwrap();

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_query() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::String("a".into()))
        .await
        .unwrap();
    txn.set("DATA", &key![2], Value::String("b".into()))
        .await
        .unwrap();

    let first = txn.query("DATA", None).await.unwrap();
    assert_eq!(first, Some(key![1.0]));

    let second = txn.query("DATA", Some(&key![1])).await.unwrap();
    assert_eq!(second, Some(key![2.0]));

    let none = txn.query("DATA", Some(&key![2])).await.unwrap();
    assert_eq!(none, None);
    txn.rollback().await.unwrap();

    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_get() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::String("val".into()))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let val = c.get("DATA", &key![1]).await.unwrap();
    assert_eq!(val, Some(Value::String("val".into())));

    let missing = c.get("DATA", &key![999]).await.unwrap();
    assert_eq!(missing, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_data() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::String("val".into()))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let d = c.data("DATA", &key![1]).await.unwrap();
    assert_eq!(d, DataStatus::HasValue);

    let d = c.data("DATA", &key![999]).await.unwrap();
    assert_eq!(d, DataStatus::NoData);

    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_order() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key!["a"], Value::Integer(1))
        .await
        .unwrap();
    txn.set("DATA", &key!["b"], Value::Integer(2))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let first = c.order("DATA", &Key::new(), None).await.unwrap();
    assert_eq!(first, Some(Subscript::String("a".into())));

    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_query() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::Integer(10)).await.unwrap();
    txn.set("DATA", &key![2], Value::Integer(20)).await.unwrap();
    txn.commit().await.unwrap();

    let first = c.query("DATA", None).await.unwrap();
    assert_eq!(first, Some(key![1.0]));

    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_list_globals() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("ALPHA", &key![1], Value::Integer(1)).await.unwrap();
    txn.set("BETA", &key![1], Value::Integer(2)).await.unwrap();
    txn.commit().await.unwrap();

    let globals = c.list_globals().await.unwrap();
    assert!(globals.contains(&"ALPHA".to_owned()));
    assert!(globals.contains(&"BETA".to_owned()));

    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_collect_streaming() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::String("a".into()))
        .await
        .unwrap();
    txn.set("DATA", &key![2], Value::String("b".into()))
        .await
        .unwrap();
    txn.set("DATA", &key![3], Value::String("c".into()))
        .await
        .unwrap();
    txn.commit().await.unwrap();

    let txn = c.txn().await.unwrap();
    let stream = txn.collect("DATA", Scan::default(), None).await.unwrap();
    let entries: Vec<_> = stream.try_collect().await.unwrap();

    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].0, key![1.0]);
    assert_eq!(entries[0].1, Value::String("a".into()));
    assert_eq!(entries[1].0, key![2.0]);
    assert_eq!(entries[2].0, key![3.0]);

    txn.commit().await.unwrap();
    c.close().await.unwrap();
}

#[tokio::test]
async fn txn_collect_with_limit() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::Integer(10)).await.unwrap();
    txn.set("DATA", &key![2], Value::Integer(20)).await.unwrap();
    txn.set("DATA", &key![3], Value::Integer(30)).await.unwrap();
    txn.commit().await.unwrap();

    let txn = c.txn().await.unwrap();
    let stream = txn.collect("DATA", Scan::default(), Some(2)).await.unwrap();
    let entries: Vec<_> = stream.try_collect().await.unwrap();

    assert_eq!(entries.len(), 2);

    txn.commit().await.unwrap();
    c.close().await.unwrap();
}

/// `[1]..=[1]` holds no key with a value, although `[1]` has a descendant
#[tokio::test]
async fn txn_collect_nothing_in_range() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1, "a"], Value::Integer(10))
        .await
        .unwrap();
    txn.set("DATA", &key![3], Value::Integer(30)).await.unwrap();
    txn.commit().await.unwrap();

    let txn = c.txn().await.unwrap();
    let scans = [
        Scan::forward(key![1]..=key![1]),
        Scan::reverse(key![1]..=key![1]),
        Scan::forward(key![4]..),
    ];
    futures::stream::iter(scans)
        .for_each(|s| {
            let txn = &txn;
            async move {
                let stream = txn.collect("DATA", s, None).await.unwrap();
                let entries: Vec<_> = stream.try_collect().await.unwrap();
                assert!(entries.is_empty());
            }
        })
        .await;

    txn.commit().await.unwrap();
    c.close().await.unwrap();
}

#[tokio::test]
async fn convenience_collect() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();

    let txn = c.txn().await.unwrap();
    txn.set("DATA", &key![1], Value::Integer(10)).await.unwrap();
    txn.set("DATA", &key![2], Value::Integer(20)).await.unwrap();
    txn.commit().await.unwrap();

    let stream = c.collect("DATA", Scan::default(), None).await.unwrap();
    let entries: Vec<_> = stream.try_collect().await.unwrap();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].1, Value::Integer(10));
    assert_eq!(entries[1].1, Value::Integer(20));

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_set_get() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    locals
        .set("TEMP", &key![1], Value::String("hi".into()))
        .await
        .unwrap();
    let val = locals.get("TEMP", &key![1]).await.unwrap();
    assert_eq!(val, Some(Value::String("hi".into())));

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_kill() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    locals.set("X", &key![1], Value::Integer(42)).await.unwrap();
    locals.kill("X", &key![1]).await.unwrap();

    let val = locals.get("X", &key![1]).await.unwrap();
    assert_eq!(val, None);

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_increment() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    let v = locals
        .increment("CTR", &key!["n"], Increment::from(10i64))
        .await
        .unwrap();
    assert_eq!(v, Value::Integer(10));

    let v = locals
        .increment("CTR", &key!["n"], Increment::from(5i64))
        .await
        .unwrap();
    assert_eq!(v, Value::Integer(15));

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_data() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    let d = locals.data("X", &key![1]).await.unwrap();
    assert_eq!(d, DataStatus::NoData);

    locals.set("X", &key![1], Value::Integer(1)).await.unwrap();
    let d = locals.data("X", &key![1]).await.unwrap();
    assert_eq!(d, DataStatus::HasValue);

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_order() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    locals
        .set("X", &key!["a"], Value::Integer(1))
        .await
        .unwrap();
    locals
        .set("X", &key!["b"], Value::Integer(2))
        .await
        .unwrap();

    let first = locals.order("X", &Key::new(), None).await.unwrap();
    assert_eq!(first, Some(Subscript::String("a".into())));

    let second = locals
        .order("X", &Key::new(), Some(&Subscript::String("a".into())))
        .await
        .unwrap();
    assert_eq!(second, Some(Subscript::String("b".into())));

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_query() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    locals.set("X", &key![1], Value::Integer(10)).await.unwrap();
    locals.set("X", &key![2], Value::Integer(20)).await.unwrap();

    let first = locals.query("X", None).await.unwrap();
    assert_eq!(first, Some(key![1.0]));

    let second = locals.query("X", Some(&key![1])).await.unwrap();
    assert_eq!(second, Some(key![2.0]));

    c.close().await.unwrap();
}

#[tokio::test]
async fn local_collect() {
    let url = serve().await;
    let c = Client::connect(&url).await.unwrap();
    let locals = c.locals();

    locals.set("X", &key![1], Value::Integer(10)).await.unwrap();
    locals.set("X", &key![2], Value::Integer(20)).await.unwrap();

    let stream = locals.collect("X", Scan::default(), None).await.unwrap();
    let entries: Vec<_> = stream.try_collect().await.unwrap();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], (key![1.0], Value::Integer(10)));
    assert_eq!(entries[1], (key![2.0], Value::Integer(20)));

    c.close().await.unwrap();
}

#[tokio::test]
async fn connect_bad_url_transport_error() {
    let res = Client::connect("http://127.0.0.1:1").await;
    let err = res.err().expect("expected connection error");
    assert!(matches!(err, client::Error::Transport(_)));
    assert_eq!(err.message(), "HTTP transport error");
}

#[tokio::test]
async fn auth_mismatch_returns_server_error() {
    let url = serve_auth("real-secret").await;
    let res = Client::connect(&url).await;

    match res {
        Err(client::Error::Server { status, .. }) => {
            assert_eq!(status, reqwest::StatusCode::UNAUTHORIZED);
        }
        Err(other) => panic!("expected Server error, got: {other:?}"),
        Ok(_) => panic!("expected error, got Ok"),
    }
}

#[tokio::test]
async fn error_status_accessor() {
    let url = serve_auth("tok").await;
    let res = Client::connect(&url).await;
    let err = res.err().expect("expected connection error");
    assert!(err.status().is_some());
}

#[tokio::test]
async fn error_message_accessor() {
    let url = serve_auth("tok").await;
    let res = Client::connect(&url).await;
    let err = res.err().expect("expected connection error");
    assert!(!err.message().is_empty());
}

mod ndjson {
    use std::io;

    use axum::http;
    use bytes::Bytes;
    use futures::{StreamExt, TryStreamExt};
    use rumps_types::{Key, Value, key};

    use crate::client::{Error, RpcHandle};

    fn mock_resp(chunks: Vec<&[u8]>) -> reqwest::Response {
        let owned: Vec<Bytes> =
            chunks.into_iter().map(Bytes::copy_from_slice).collect();
        let stream =
            futures::stream::iter(owned.into_iter().map(Ok::<_, io::Error>));
        let body = reqwest::Body::wrap_stream(stream);
        let http_resp =
            http::Response::builder().status(200).body(body).unwrap();
        reqwest::Response::from(http_resp)
    }

    async fn collect(resp: reqwest::Response) -> Vec<(Key, Value)> {
        RpcHandle::ndjson(resp).try_collect().await.unwrap()
    }

    #[tokio::test]
    async fn multi_chunk_reassembly() {
        let resp = mock_resp(vec![
            b"{\"key\":[1.0],\"value\":10}\n",
            b"{\"key\":[2.0],\"value\":20}\n",
            b"{\"key\":[3.0],\"value\":30}\n",
        ]);
        let entries = collect(resp).await;

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], (key![1.0], Value::Integer(10)));
        assert_eq!(entries[1], (key![2.0], Value::Integer(20)));
        assert_eq!(entries[2], (key![3.0], Value::Integer(30)));
    }

    #[tokio::test]
    async fn partial_line_spanning_chunks() {
        let resp = mock_resp(vec![
            b"{\"key\":[1.0],\"val",
            b"ue\":10}\n{\"ke",
            b"y\":[2.0],\"value\":20}\n",
        ]);
        let entries = collect(resp).await;

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (key![1.0], Value::Integer(10)));
        assert_eq!(entries[1], (key![2.0], Value::Integer(20)));
    }

    #[tokio::test]
    async fn trailing_line_without_newline() {
        let resp = mock_resp(vec![
            b"{\"key\":[1.0],\"value\":10}\n",
            b"{\"key\":[2.0],\"value\":20}",
        ]);
        let entries = collect(resp).await;

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0], (key![1.0], Value::Integer(10)));
        assert_eq!(entries[1], (key![2.0], Value::Integer(20)));
    }

    #[tokio::test]
    async fn empty_stream() {
        let resp = mock_resp(vec![]);
        let entries = collect(resp).await;

        assert!(entries.is_empty());
    }

    /// Only keys that have a value are streamed, so a line whose value is
    /// `null` or missing is malformed; the line before it still parses
    #[tokio::test]
    async fn line_without_a_value() {
        let bad: [&[u8]; 2] =
            [b"{\"key\":[100],\"value\":null}\n", b"{\"key\":[100]}\n"];
        futures::stream::iter(bad)
            .for_each(|l| async move {
                let resp =
                    mock_resp(vec![b"{\"key\":[1.0],\"value\":10}\n", l]);
                let got: Vec<_> = RpcHandle::ndjson(resp).collect().await;
                match got.as_slice() {
                    [Ok(e), Err(Error::Parse(_))] => {
                        assert_eq!(*e, (key![1.0], Value::Integer(10)));
                    }
                    other => {
                        panic!("expected an entry and an error: {other:?}")
                    }
                }
            })
            .await;
    }

    #[tokio::test]
    async fn interleaved_small_and_large_chunks() {
        let large = b"{\"key\":[1.0,\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"],\"value\":\"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"}\n";
        let resp = mock_resp(vec![
            b"{",
            b"\"key\":[0.0],\"value\":1}\n",
            large.as_slice(),
            b"{\"key\":",
            b"[2.0],\"value\"",
            b":99}\n",
        ]);
        let entries = collect(resp).await;

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].0, key![0.0]);
        assert_eq!(entries[0].1, Value::Integer(1));
        assert_eq!(
            entries[1].0,
            key![1.0, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]
        );
        assert_eq!(
            entries[1].1,
            Value::String("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into())
        );
        assert_eq!(entries[2].0, key![2.0]);
        assert_eq!(entries[2].1, Value::Integer(99));
    }
}
