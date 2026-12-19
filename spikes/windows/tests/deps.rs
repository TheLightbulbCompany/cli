use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ALPN: &[u8] = b"spike/1";

async fn bind(alpn: bool) -> Endpoint {
    let mut b = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled);
    if alpn {
        b = b.alpns(vec![ALPN.to_vec()]);
    }
    b.bind().await.unwrap()
}

#[tokio::test]
async fn two_endpoints_talk_over_loopback() {
    let server = bind(true).await;
    let client = bind(false).await;
    let port = server.bound_sockets().first().unwrap().port();
    let addr =
        EndpointAddr::new(server.id()).with_ip_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    let accept = tokio::spawn({
        let server = server.clone();
        async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.accept().unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let mut got = [0u8; 2];
            recv.read_exact(&mut got).await.unwrap();
            send.write_all(&got).await.unwrap();
            conn.closed().await;
        }
    });
    let conn = client.connect(addr, ALPN).await.unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(b"hi").await.unwrap();
    let mut got = [0u8; 2];
    recv.read_exact(&mut got).await.unwrap();
    assert_eq!(&got, b"hi");
    conn.close(0u32.into(), b"done");
    accept.await.unwrap();
}

#[tokio::test]
async fn mdns_lookup_starts() {
    let ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .address_lookup(iroh_mdns_address_lookup::MdnsAddressLookup::builder())
        .bind()
        .await
        .unwrap();
    ep.close().await;
}

#[test]
fn sqlite_opens_with_fts5() {
    let db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE VIRTUAL TABLE t USING fts5(x); INSERT INTO t VALUES ('hello world');")
        .unwrap();
    let n: i64 = db
        .query_row("SELECT count(*) FROM t WHERE t MATCH 'hello'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn ring_signs() {
    let key = SecretKey::generate();
    let sig = key.sign(b"msg");
    key.public().verify(b"msg", &sig).unwrap();
    assert!(key.public().verify(b"other", &sig).is_err());
}

// model2vec-rs and tokenizers are only proved to link and build on Windows.
#[test]
fn embedding_crates_link() {
    let _ = std::any::type_name::<model2vec_rs::model::StaticModel>();
    let _ = std::any::type_name::<tokenizers::Tokenizer>();
}
