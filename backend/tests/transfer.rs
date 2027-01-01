use reqwest::{Client, Response, StatusCode, header};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    net::TcpListener,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const CHUNK: usize = 4 * 1024 * 1024;

struct Server {
    child: Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Server {
    async fn start(data: &TempDir, scrub: bool, options: &[(&str, &str)]) -> Self {
        let address = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let base = format!("http://{address}/api");
        let mut command = Command::new(env!("CARGO_BIN_EXE_parcel"));
        command
            .args(["serve", "--bind", &address.to_string(), "--data"])
            .arg(data.path())
            .envs(options.iter().copied())
            .stdout(Stdio::null());
        if scrub {
            command.arg("--scrub");
        }
        let child = command.spawn().unwrap();
        let server = Self { child, base };
        let client = Client::new();
        for _ in 0..100 {
            if let Ok(result) = client.get(format!("{}/health", server.base)).send().await
                && result.status().is_success()
            {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("test server never became ready");
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        self.child.wait().unwrap();
    }

    async fn create(&self, client: &Client, filename: &str, parts: &[&[u8]]) -> Response {
        let hashes: Vec<_> = parts
            .iter()
            .map(|part| hex::encode(Sha256::digest(part)))
            .collect();
        client
            .post(format!("{}/transfers", self.base))
            .json(&json!({
                "filename": filename,
                "size": parts.iter().map(|part| part.len()).sum::<usize>(),
                "hours": 1,
                "hashes": hashes,
            }))
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn kill_resume_download_and_rotate() {
    let data = TempDir::new().unwrap();
    let client = Client::new();
    let first = vec![126; CHUNK];
    let second = b"parcel";
    let mut server = Server::start(&data, false, &[]).await;
    let response = server
        .create(&client, "piñata.dat", &[&first, second])
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: Value = response.json().await.unwrap();
    let id = created["id"].as_str().unwrap();
    let owner = created["owner_token"].as_str().unwrap();
    let url = format!("{}/transfers/{id}", server.base);
    let send_first = || {
        client
            .put(format!("{url}/chunks/0"))
            .bearer_auth(owner)
            .body(first.clone())
            .send()
    };
    let (a, b) = tokio::join!(send_first(), send_first());
    assert_eq!(a.unwrap().status(), 204);
    assert_eq!(b.unwrap().status(), 204);
    assert_eq!(
        client
            .post(format!("{url}/share"))
            .bearer_auth(owner)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    let bad = client
        .put(format!("{url}/chunks/1"))
        .bearer_auth(owner)
        .body("Parcel")
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 422);
    let dir = data.path().join("chunks").join(id);
    std::fs::write(dir.join("1"), second).unwrap();
    std::fs::write(dir.join(".part-recovery"), b"incomplete").unwrap();
    server.stop();
    let mut server = Server::start(&data, false, &[]).await;
    assert!(!dir.join("1").exists());
    assert!(!dir.join(".part-recovery").exists());

    let url = format!("{}/transfers/{id}", server.base);
    let status: Value = client
        .get(&url)
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["confirmed"], json!([0]));
    assert_eq!(status["confirmed_bytes"], CHUNK);
    assert_eq!(
        client
            .put(format!("{url}/chunks/1"))
            .bearer_auth(owner)
            .body(&second[..])
            .send()
            .await
            .unwrap()
            .status(),
        204
    );
    let rotate = || {
        client
            .post(format!("{url}/share"))
            .bearer_auth(owner)
            .send()
    };
    let share: Value = rotate().await.unwrap().json().await.unwrap();
    let token = share["token"].as_str().unwrap();
    let download = format!("{}/shares/{token}/download", server.base);

    assert_eq!(
        client
            .get(&url)
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client.head(&download).send().await.unwrap().headers()[header::CONTENT_LENGTH],
        (CHUNK + second.len()).to_string()
    );
    assert_eq!(
        client
            .get(&download)
            .header(header::RANGE, "bytes=0-1,5-6")
            .send()
            .await
            .unwrap()
            .status(),
        416
    );
    let range = client
        .get(&download)
        .header(header::RANGE, format!("bytes={}-{}", CHUNK - 2, CHUNK + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(range.status(), 206);
    assert_eq!(
        range.bytes().await.unwrap().as_ref(),
        &[126, 126, b'p', b'a']
    );
    let full = client
        .get(&download)
        .header(header::RANGE, "bytes=-2")
        .header(header::IF_RANGE, "\"old\"")
        .send()
        .await
        .unwrap();
    assert_eq!(full.status(), 200);
    assert_eq!(full.headers()[header::CACHE_CONTROL], "no-store");
    assert!(
        full.headers()[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("pi%C3%B1ata.dat")
    );
    assert_eq!(
        full.bytes().await.unwrap().as_ref(),
        [first.as_slice(), second].concat()
    );
    let replacement: Value = rotate().await.unwrap().json().await.unwrap();
    assert_ne!(replacement, share);
    assert_eq!(client.get(&download).send().await.unwrap().status(), 404);

    // A same-length bit flip invalidates the checkpoint and any issued link after a scrub.
    std::fs::write(dir.join("1"), b"Parcel").unwrap();
    server.stop();
    let server = Server::start(&data, true, &[]).await;
    let url = format!("{}/transfers/{id}", server.base);
    let status: Value = client
        .get(&url)
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["confirmed"], json!([0]));
    assert_eq!(status["complete"], false);
    let token = replacement["token"].as_str().unwrap();
    assert_eq!(
        client
            .get(format!("{}/shares/{token}", server.base))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

#[tokio::test]
async fn quota_empty_transfer_and_expiration() {
    let data = TempDir::new().unwrap();
    let client = Client::new();
    let server = Server::start(&data, false, &[("PARCEL_MAX_TRANSFERS", "1")]).await;
    let created: Value = server
        .create(&client, "empty", &[])
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(server.create(&client, "more", &[]).await.status(), 507);
    let id = created["id"].as_str().unwrap();
    let owner = created["owner_token"].as_str().unwrap();
    let share: Value = client
        .post(format!("{}/transfers/{id}/share", server.base))
        .bearer_auth(owner)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = share["token"].as_str().unwrap();
    let url = format!("{}/shares/{token}/download", server.base);
    let response = client.get(&url).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.bytes().await.unwrap().len(), 0);
    assert_eq!(
        client
            .get(&url)
            .header(header::RANGE, "bytes=-1")
            .send()
            .await
            .unwrap()
            .status(),
        416
    );

    let options =
        sqlx::sqlite::SqliteConnectOptions::new().filename(data.path().join("parcel.sqlite3"));
    let db = sqlx::SqlitePool::connect_with(options).await.unwrap();
    sqlx::query("UPDATE transfers SET expires = 0")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(client.get(url).send().await.unwrap().status(), 404);
    assert_eq!(
        client
            .get(format!("{}/transfers/{id}", server.base))
            .bearer_auth(owner)
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}
