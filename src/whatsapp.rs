//! The WhatsApp Cloud API: messages, media, and this number's own profile.

use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

const API_URL: &str = "https://graph.facebook.com/v26.0";
// The Cloud API's error code for a free-form message sent more than 24 hours
// after the recipient last wrote to us.
const OUTSIDE_WINDOW: i64 = 131047;
// The largest profile picture we'll fetch and upload.
pub const MAX_PICTURE_BYTES: usize = 5 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    access_token: String,
    phone_number_id: String,
    // Uploads (the profile picture) go through the Meta app; unset disables them.
    app_id: Option<String>,
}

/// An image, checked to be a JPEG or PNG.
pub struct Image {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

/// This number's name and business profile, as WhatsApp has them.
pub struct Profile {
    pub phone: Value,
    pub business: Value,
}

impl Client {
    pub fn new(access_token: String, phone_number_id: String, app_id: Option<String>) -> Self {
        // IPv4 only: sends from the Hetzner VM's IPv6 address fail with
        // (#131005) Access denied, while the same token works over IPv4.
        let http = ipv4_client(reqwest::Client::builder());
        Self {
            http,
            access_token,
            phone_number_id,
            app_id,
        }
    }

    /// Sends `text` to `to` (digits with country code) and returns WhatsApp's
    /// message ID. With `reply_to`, it quotes that message.
    pub async fn send_text(&self, to: &str, text: &str, reply_to: Option<&str>) -> Result<String> {
        let mut body = json!({
            "messaging_product": "whatsapp",
            "to": to,
            "type": "text",
            "text": { "body": text }
        });
        if let Some(reply_to) = reply_to {
            body["context"] = json!({ "message_id": reply_to });
        }
        let reply = self.post_message(&body).await?;
        let id = reply["messages"][0]["id"]
            .as_str()
            .context("WhatsApp API reply had no message ID")?;
        Ok(id.to_string())
    }

    /// Marks an incoming message, and everything before it in the
    /// conversation, as read (blue ticks). With `typing`, the contact also sees
    /// "typing…" until this number replies or about 25 seconds pass.
    pub async fn mark_read(&self, message_id: &str, typing: bool) -> Result<()> {
        let mut body = json!({
            "messaging_product": "whatsapp",
            "status": "read",
            "message_id": message_id
        });
        if typing {
            body["typing_indicator"] = json!({ "type": "text" });
        }
        self.post_message(&body).await?;
        Ok(())
    }

    /// Downloads a contact's media (Meta keeps it for about 30 days).
    pub async fn download_media(&self, media_id: &str) -> Result<Image> {
        let info = self
            .graph(self.http.get(format!("{API_URL}/{media_id}")))
            .await
            .context("looking up the media")?;
        let url = info["url"].as_str().context("media lookup had no URL")?;
        let resp = self
            .http
            .get(url)
            .bearer_auth(&self.access_token)
            .send()
            .await
            .context("downloading the media")?;
        if !resp.status().is_success() {
            bail!("downloading the media returned {}", resp.status());
        }
        image(read_capped(resp).await?)
    }

    /// Fetches an image from a public https URL. Guarded, because this server
    /// sits on a private network: only https, only public addresses, no
    /// redirects, and at most MAX_PICTURE_BYTES.
    pub async fn fetch_image(&self, url: &str) -> Result<Image> {
        let parsed = reqwest::Url::parse(url).context("not a valid URL")?;
        if parsed.scheme() != "https" {
            bail!("only https URLs are fetched");
        }
        let host = parsed.host_str().context("URL has no host")?;
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addr = tokio::net::lookup_host((host, port))
            .await
            .with_context(|| format!("resolving {host}"))?
            .find(|a| matches!(a.ip(), IpAddr::V4(ip) if is_public(ip)))
            .with_context(|| format!("{host} has no public IPv4 address"))?;
        // Pin the address we checked, so a second lookup can't swap in another.
        let http = ipv4_client(
            reqwest::Client::builder()
                .resolve(host, addr)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(FETCH_TIMEOUT),
        );
        let resp = http.get(parsed).send().await.context("fetching the image")?;
        if !resp.status().is_success() {
            bail!("fetching the image returned {}", resp.status());
        }
        image(read_capped(resp).await?)
    }

    /// Makes `picture` this number's profile picture: uploads it through the
    /// Meta app (Resumable Upload API), then sets the handle on the profile.
    pub async fn set_profile_picture(&self, picture: &Image) -> Result<()> {
        let app_id = self
            .app_id
            .as_deref()
            .context("WHATSAPP_APP_ID isn't set, so pictures can't be uploaded")?;
        let len = picture.bytes.len().to_string();
        let session = self
            .graph(self.http.post(url(
                &format!("{API_URL}/{app_id}/uploads"),
                &[
                    ("file_name", "profile"),
                    ("file_length", &len),
                    ("file_type", picture.mime),
                ],
            )?))
            .await
            .context("starting the upload")?;
        let session = session["id"].as_str().context("upload had no session ID")?;
        let uploaded = self
            .graph(
                self.http
                    .post(format!("{API_URL}/{session}"))
                    // This endpoint wants `OAuth`, not `Bearer`.
                    .header("Authorization", format!("OAuth {}", self.access_token))
                    .header("file_offset", "0")
                    .body(picture.bytes.clone()),
            )
            .await
            .context("uploading the picture")?;
        let handle = uploaded["h"].as_str().context("upload had no file handle")?;
        let body = json!({
            "messaging_product": "whatsapp",
            "profile_picture_handle": handle,
        });
        self.graph(self.http.post(self.business_profile_url()).json(&body))
            .await
            .context("setting the profile picture")?;
        Ok(())
    }

    /// Asks Meta to change this number's display name. Meta reviews it first.
    pub async fn request_display_name(&self, name: &str) -> Result<()> {
        self.graph(
            self.http.post(url(
                &format!("{API_URL}/{}", self.phone_number_id),
                &[("new_display_name", name)],
            )?),
        )
        .await?;
        Ok(())
    }

    pub async fn profile(&self) -> Result<Profile> {
        let phone = self
            .graph(
                self.http.get(url(
                    &format!("{API_URL}/{}", self.phone_number_id),
                    &[(
                        "fields",
                        "verified_name,display_phone_number,name_status,new_display_name,new_name_status",
                    )],
                )?),
            )
            .await
            .context("reading the phone number")?;
        let business = self
            .graph(
                self.http.get(url(
                    &self.business_profile_url(),
                    &[("fields", "about,description,profile_picture_url")],
                )?),
            )
            .await
            .context("reading the business profile")?;
        let business = business["data"][0].clone();
        Ok(Profile { phone, business })
    }

    fn business_profile_url(&self) -> String {
        format!("{API_URL}/{}/whatsapp_business_profile", self.phone_number_id)
    }

    async fn post_message(&self, body: &Value) -> Result<Value> {
        let req = self
            .http
            .post(format!("{API_URL}/{}/messages", self.phone_number_id))
            .json(body);
        self.graph(req).await.map_err(|e| {
            if e.downcast_ref::<GraphError>().map(|g| g.code) == Some(Some(OUTSIDE_WINDOW)) {
                anyhow::anyhow!(
                    "WhatsApp only delivers free-form messages within 24 hours of the contact's last message to this number, and that window has closed; they need to message it first ({e})"
                )
            } else {
                e
            }
        })
    }

    /// Sends a Graph API request (with the access token, unless the request
    /// already carries its own Authorization) and returns the JSON reply.
    async fn graph(&self, req: reqwest::RequestBuilder) -> Result<Value> {
        let req = req.build().context("building the WhatsApp API request")?;
        let mut req = req;
        if !req.headers().contains_key("authorization") {
            let value = format!("Bearer {}", self.access_token).parse()?;
            req.headers_mut().insert("authorization", value);
        }
        let resp = self
            .http
            .execute(req)
            .await
            .context("calling the WhatsApp API")?;
        let status = resp.status();
        let reply: Value = resp
            .json()
            .await
            .context("reading the WhatsApp API's reply")?;
        if !status.is_success() {
            let message = reply["error"]["message"]
                .as_str()
                .unwrap_or("unknown error")
                .to_string();
            let code = reply["error"]["code"].as_i64();
            Err(GraphError {
                status,
                code,
                message,
            })?;
        }
        Ok(reply)
    }
}

#[derive(Debug)]
struct GraphError {
    status: reqwest::StatusCode,
    code: Option<i64>,
    message: String,
}

impl std::fmt::Display for GraphError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "WhatsApp API returned {}: {}", self.status, self.message)
    }
}

impl std::error::Error for GraphError {}

fn url(base: &str, params: &[(&str, &str)]) -> Result<reqwest::Url> {
    reqwest::Url::parse_with_params(base, params).context("building a WhatsApp API URL")
}

fn ipv4_client(builder: reqwest::ClientBuilder) -> reqwest::Client {
    builder
        .local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
        .build()
        .expect("building the HTTP client")
}

/// Reads a response body, refusing anything over MAX_PICTURE_BYTES.
async fn read_capped(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let too_big = || format!("image is over {} MB", MAX_PICTURE_BYTES / 1024 / 1024);
    if resp.content_length().is_some_and(|n| n as usize > MAX_PICTURE_BYTES) {
        bail!(too_big());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.context("reading the image")? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_PICTURE_BYTES {
            bail!(too_big());
        }
    }
    Ok(bytes)
}

/// Checks the bytes themselves (not a Content-Type header) for JPEG or PNG.
fn image(bytes: Vec<u8>) -> Result<Image> {
    let mime = if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else {
        bail!("not a JPEG or PNG image");
    };
    Ok(Image { bytes, mime })
}

/// Whether an address is on the public internet: not private, loopback,
/// link-local, shared (CGNAT), documentation, benchmarking, multicast, or reserved.
fn is_public(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || a == 0
        || a >= 240
        || (a == 100 && (64..128).contains(&b))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 192 && b == 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses() {
        let public = ["1.1.1.1", "157.240.0.35", "8.8.8.8"];
        let not = [
            "10.0.0.2", "127.0.0.1", "169.254.169.254", "172.16.0.1", "192.168.1.1",
            "100.64.0.1", "0.0.0.0", "255.255.255.255", "224.0.0.1", "198.18.0.1",
            "192.0.0.8", "240.0.0.1",
        ];
        assert!(public.iter().all(|ip| is_public(ip.parse().unwrap())));
        assert!(not.iter().all(|ip| !is_public(ip.parse().unwrap())));
    }

    #[test]
    fn recognizes_images_by_content() {
        assert_eq!(image(vec![0xFF, 0xD8, 0xFF, 0xE0]).unwrap().mime, "image/jpeg");
        assert_eq!(image(b"\x89PNG\r\n\x1a\nrest".to_vec()).unwrap().mime, "image/png");
        assert!(image(b"<html>".to_vec()).is_err());
    }
}
