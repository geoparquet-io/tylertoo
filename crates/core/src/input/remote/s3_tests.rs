//! S3 inputs read end to end from local servers standing in for S3 and for
//! the ECS and EC2 credential endpoints (#954). Each test runs in its own
//! child process, because the SDK takes its configuration from `AWS_*`.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use object_store::ObjectStoreExt;

use super::{runtime, store_and_location, InputError};
use crate::input_set::ConvertSource;

const OBJECT: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../tests/fixtures/properties/overture-names.parquet"
));
const URL: &str = "s3://bucket954/0.parquet";

fn run_in_child(test: &str) -> bool {
    crate::test_env::run_in_child(module_path!(), test, &[])
}

/// Serve `answer(request head) -> (status and headers, body)` on localhost.
/// Returns the origin and the head of every request received.
fn serve(
    answer: impl Fn(&str) -> (String, Vec<u8>) + Send + Sync + 'static,
) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (answer, log) = (Arc::new(answer), Arc::clone(&seen));
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (answer, log) = (Arc::clone(&answer), Arc::clone(&log));
            std::thread::spawn(move || {
                let head: String = BufReader::new(stream.try_clone().unwrap())
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .map(|line| line.to_ascii_lowercase() + "\n")
                    .collect();
                log.lock().unwrap().push(head.clone());
                let (status, body) = answer(&head);
                let _ = write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(&body);
            });
        }
    });
    (origin, seen)
}

/// An S3 endpoint where every object exists, as the only AWS configuration.
fn serve_s3() -> Arc<Mutex<Vec<String>>> {
    let (origin, seen) = serve(|head| {
        let size = OBJECT.len();
        let object = "ETag: \"954\"\r\nLast-Modified: Wed, 21 Oct 2015 07:28:00 GMT";
        if head.starts_with("head") {
            let status = format!("200 OK\r\n{object}\r\nContent-Length: {size}");
            return (status, Vec::new());
        }
        let range = head
            .lines()
            .find_map(|l| l.strip_prefix("range: bytes="))
            .expect("ranged GET");
        let (start, end) = range.split_once('-').unwrap();
        let body = &OBJECT[start.parse().unwrap()..=end.parse().unwrap()];
        (
            format!(
                "206 Partial Content\r\n{object}\r\nContent-Length: {}\r\n\
                 Content-Range: bytes {range}/{size}",
                body.len()
            ),
            body.to_vec(),
        )
    });
    for (name, value) in [
        ("AWS_ENDPOINT_URL", origin.as_str()),
        ("AWS_ALLOW_HTTP", "true"),
        ("AWS_REGION", "us-east-1"),
        ("AWS_CONFIG_FILE", "no-such-file"),
        ("AWS_SHARED_CREDENTIALS_FILE", "no-such-file"),
        ("AWS_EC2_METADATA_DISABLED", "true"),
    ] {
        std::env::set_var(name, value);
    }
    seen
}

/// An ECS credential endpoint, which throttles while `throttled` is set.
fn serve_ecs(throttled: &Arc<Mutex<bool>>) -> Arc<Mutex<Vec<String>>> {
    let throttled = Arc::clone(throttled);
    let (origin, seen) = serve(move |_| {
        // Long enough for concurrent inputs to overlap here.
        std::thread::sleep(std::time::Duration::from_millis(50));
        if *throttled.lock().unwrap() {
            let status = "429 Too Many Requests\r\nContent-Length: 0";
            return (status.to_string(), Vec::new());
        }
        let body = r#"{"AccessKeyId":"AKIA954","SecretAccessKey":"s","Token":"t",
                       "Expiration":"2099-01-01T00:00:00Z"}"#;
        let status = format!(
            "200 OK\r\nContent-Type: application/json\r\nContent-Length: {}",
            body.len()
        );
        (status, body.into())
    });
    std::env::set_var("AWS_CONTAINER_CREDENTIALS_FULL_URI", format!("{origin}/c"));
    seen
}

/// An EC2 metadata service that answers every token request with `status`.
fn serve_ec2_metadata(status: &'static str) -> Arc<Mutex<Vec<String>>> {
    let (origin, seen) = serve(move |_| (format!("{status}\r\nContent-Length: 0"), Vec::new()));
    std::env::remove_var("AWS_EC2_METADATA_DISABLED");
    std::env::set_var("AWS_EC2_METADATA_SERVICE_ENDPOINT", origin);
    seen
}

/// Open 40 listed objects of one bucket (a HEAD and the footer each), then
/// read a range of each.
fn read_inputs() -> Result<(), InputError> {
    let urls: Vec<String> = (0..40)
        .map(|i| URL.replace("/0.", &format!("/{i}.")))
        .collect();
    ConvertSource::from_input_list(&urls)?;
    let objects: Vec<_> = urls
        .iter()
        .map(|url| store_and_location(url))
        .collect::<Result<_, _>>()?;
    runtime().block_on(async {
        let reads = objects
            .iter()
            .map(|(store, at)| store.get_range(at, 10..20));
        for read in futures_util::future::join_all(reads).await {
            assert_eq!(read.unwrap().len(), 10);
        }
    });
    Ok(())
}

/// How many requests S3 received since the last call, as (signed, unsigned).
fn signed_and_unsigned(s3: &Mutex<Vec<String>>) -> (usize, usize) {
    let seen = std::mem::take(&mut *s3.lock().unwrap());
    let signed = seen.iter().filter(|h| h.contains("\nauthorization: aws4"));
    let signed = signed.count();
    (signed, seen.len() - signed)
}

#[test]
fn inputs_of_one_bucket_share_a_store_and_a_credential_load() {
    if !run_in_child("inputs_of_one_bucket_share_a_store_and_a_credential_load") {
        return;
    }
    let s3 = serve_s3();
    let ecs = serve_ecs(&Arc::new(Mutex::new(false)));
    read_inputs().expect("signed");
    assert!(matches!(signed_and_unsigned(&s3), (80.., 0)));
    assert_eq!(ecs.lock().unwrap().len(), 1, "one credential load");

    // Inputs that race to open a new bucket get the same store.
    let store = || store_and_location("s3://raced954/0.parquet").unwrap().0;
    let stores: Vec<_> = std::thread::scope(|scope| {
        let racing: Vec<_> = (0..8).map(|_| scope.spawn(store)).collect();
        racing.into_iter().map(|t| t.join().unwrap()).collect()
    });
    assert!(stores.iter().all(|s| Arc::ptr_eq(s, &stores[0])));
    assert_eq!(ecs.lock().unwrap().len(), 2, "one more for its bucket");
}

#[test]
fn a_throttled_credential_endpoint_is_an_error_and_not_anonymous_access() {
    if !run_in_child("a_throttled_credential_endpoint_is_an_error_and_not_anonymous_access") {
        return;
    }
    let s3 = serve_s3();
    let throttled = Arc::new(Mutex::new(true));
    let ecs = serve_ecs(&throttled);
    let error = read_inputs().expect_err("throttled").to_string();
    assert!(error.contains("429"), "names the cause: {error}");
    assert!(
        error.contains("AWS_SKIP_SIGNATURE=true"),
        "names the way out: {error}"
    );
    assert_eq!(
        signed_and_unsigned(&s3),
        (0, 0),
        "nothing was sent unsigned"
    );

    // The inputs connecting at once share the failure. A second load is only
    // for a worker that reached the store just as the first one failed.
    let asked = ecs.lock().unwrap().len();
    assert!(asked <= 2, "asked the throttled endpoint {asked} times");

    // The failure is not cached: the same process reads once ECS recovers.
    *throttled.lock().unwrap() = false;
    read_inputs().expect("recovered");
    assert!(matches!(signed_and_unsigned(&s3), (80.., 0)));
}

#[test]
fn skip_signature_never_contacts_the_credential_endpoint() {
    if !run_in_child("skip_signature_never_contacts_the_credential_endpoint") {
        return;
    }
    let s3 = serve_s3();
    let ecs = serve_ecs(&Arc::new(Mutex::new(true)));
    // Any spelling object_store accepts.
    std::env::set_var("AWS_SKIP_SIGNATURE", "Yes");
    read_inputs().expect("unsigned");
    assert!(matches!(signed_and_unsigned(&s3), (0, 80..)));
    assert_eq!(ecs.lock().unwrap().len(), 0);
}

#[test]
fn public_buckets_are_read_unsigned_when_no_credentials_are_configured() {
    if !run_in_child("public_buckets_are_read_unsigned_when_no_credentials_are_configured") {
        return;
    }
    let s3 = serve_s3();
    read_inputs().expect("unsigned");
    assert!(matches!(signed_and_unsigned(&s3), (0, 80..)));

    // Azure and GCP machines answer at EC2's metadata address, but give no
    // EC2 token. That is no AWS configuration either.
    let asked = serve_ec2_metadata("400 Bad Request");
    read_inputs().expect("unsigned");
    assert!(matches!(signed_and_unsigned(&s3), (0, 80..)));
    assert!(!asked.lock().unwrap().is_empty(), "the metadata was asked");
}

#[test]
fn a_throttled_ec2_metadata_service_is_an_error_and_not_anonymous_access() {
    if !run_in_child("a_throttled_ec2_metadata_service_is_an_error_and_not_anonymous_access") {
        return;
    }
    let s3 = serve_s3();
    serve_ec2_metadata("429 Too Many Requests");
    let error = read_inputs().expect_err("throttled").to_string();
    assert!(error.contains("AWS_SKIP_SIGNATURE=true"), "{error}");
    assert_eq!(signed_and_unsigned(&s3), (0, 0));
}
