//! Signature V4 for the S3 gateway, protocol section 7.

use std::time::SystemTime;

use aws_credential_types::Credentials;
use aws_sigv4::http_request::{
    PayloadChecksumKind, PercentEncodingMode, SignableBody, SignableRequest, SigningSettings,
    UriPathNormalizationMode, sign,
};
use aws_sigv4::sign::v4;

use crate::{CellsError, RemotePath, Result};

/// A constant of the server, not a secret of ours.
const SECRET_KEY: &str = "gatewaysecret";

/// Percent encodes everything except the unreserved characters.
pub(crate) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `/data/{slug}/{relative path}` with every segment encoded once.
pub(crate) fn object_path(path: &RemotePath) -> String {
    let mut out = format!("/data/{}", encode(&path.slug));
    for segment in path.rel.segments() {
        out.push('/');
        out.push_str(&encode(segment));
    }
    out
}

/// The headers that sign the request. `url` must be exactly the address that is sent.
pub(crate) fn signed_headers(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    access_key: &str,
    time: SystemTime,
) -> Result<Vec<(String, String)>> {
    let failed = |e: &dyn std::fmt::Display| CellsError::server("signing", e.to_string());

    let mut settings = SigningSettings::default();
    settings.percent_encoding_mode = PercentEncodingMode::Single;
    settings.payload_checksum_kind = PayloadChecksumKind::XAmzSha256;
    settings.uri_path_normalization_mode = UriPathNormalizationMode::Disabled;

    let identity = Credentials::new(access_key, SECRET_KEY, None, None, "cells").into();
    let params = v4::SigningParams::builder()
        .identity(&identity)
        .region("us-east-1")
        .name("s3")
        .time(time)
        .settings(settings)
        .build()
        .map_err(|e| failed(&e))?
        .into();
    let request = SignableRequest::new(
        method,
        url,
        headers.iter().copied(),
        SignableBody::UnsignedPayload,
    )
    .map_err(|e| failed(&e))?;
    let (instructions, _signature) = sign(request, &params).map_err(|e| failed(&e))?.into_parts();
    let (signed, _query) = instructions.into_parts();
    Ok(signed
        .iter()
        .map(|h| (h.name().to_string(), h.value().to_string()))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RelPath;

    #[test]
    fn encodes_each_segment_once() {
        let path = RemotePath::new("ws", RelPath::new("a b/ü+#%.txt").unwrap());
        assert_eq!(object_path(&path), "/data/ws/a%20b/%C3%BC%2B%23%25.txt");
    }

    #[test]
    fn signs_the_payload_as_unsigned() {
        let headers = signed_headers(
            "GET",
            "https://x/data/ws/a?partNumber=1",
            &[],
            "key",
            SystemTime::UNIX_EPOCH,
        )
        .unwrap();
        let get = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("x-amz-content-sha256"), Some("UNSIGNED-PAYLOAD"));
        assert!(
            get("authorization")
                .unwrap()
                .contains("Credential=key/19700101/us-east-1/s3/aws4_request")
        );
    }
}
