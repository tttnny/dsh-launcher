pub async fn read_body(
    mut response: reqwest::Response,
    limit: usize,
    oversized: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(oversized.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("读取 HTTP 响应失败：{error}"))?
    {
        if chunk.len() > limit - bytes.len() {
            return Err(oversized.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    async fn chunked_body(
        chunks: &'static [&'static [u8]],
        limit: usize,
        end_before_result: bool,
    ) -> Result<Vec<u8>, String> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (finished, result_seen) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).unwrap();
                request.push(byte[0]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap();
            for chunk in chunks {
                write!(stream, "{:x}\r\n", chunk.len()).unwrap();
                stream.write_all(chunk).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            if end_before_result {
                stream.write_all(b"0\r\n\r\n").unwrap();
            } else {
                result_seen
                    .recv_timeout(std::time::Duration::from_secs(3))
                    .unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let response = client.get(url).send().await.unwrap();
        assert!(response.content_length().is_none());
        let result = read_body(response, limit, "too big").await;
        let _ = finished.send(());
        server.join().unwrap();
        result
    }

    #[tokio::test]
    async fn chunked_responses_obey_the_limit_without_content_length() {
        assert_eq!(
            chunked_body(&[b"abc", b"de"], 5, true).await.unwrap(),
            b"abcde"
        );
        assert_eq!(
            chunked_body(&[b"abc", b"def"], 5, false).await.unwrap_err(),
            "too big"
        );
    }
}
