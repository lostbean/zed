//! Tells the user's other devices when a thread finished or needs them.
//!
//! Alerts travel through the push service of the browser, such as Apple's. They are encrypted, so
//! the service only learns that there is one.

use crate::{
    thread_family,
    thread_metadata_store::{ThreadId, ThreadMetadataStore},
};
use agent::ManagedThreadStatus;
use agent_settings::AgentSettings;
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::{Engine as _, prelude::BASE64_URL_SAFE_NO_PAD as BASE64};
use collections::HashMap;
use db::kvp::KeyValueStore;
use futures::FutureExt as _;
use gpui::{App, AppContext as _, AsyncApp, Global, Task};
use http_client::{AsyncBody, Request, StatusCode};
use ring::{
    aead, agreement, digest, hkdf,
    rand::{SecureRandom as _, SystemRandom},
    signature::{self, EcdsaKeyPair, KeyPair as _},
};
use serde::{Deserialize, Serialize};
use settings::Settings as _;
use std::time::{Duration, Instant};
use url::Url;
use util::{ResultExt as _, truncate_and_trailoff};

const DEVICES_KEY: &str = "agent-remote-notification-devices";
const SIGNING_KEY: &str = "agent-remote-notification-key";
/// Kept short of what push services accept, whatever the title contains.
const MAX_TITLE_CHARS: usize = 120;
const MAX_DEVICES: usize = 20;
/// How long the push service keeps an alert for a device without a connection.
const TIME_TO_LIVE: Duration = Duration::from_secs(24 * 60 * 60);
/// Apple refuses more than a day.
const TOKEN_LIFETIME: chrono::Duration = chrono::Duration::hours(12);
/// A thread that stopped may still settle its last prompt, or go on with a queued message.
const SETTLING_TIME: Duration = Duration::from_millis(500);
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
];
/// A device that shows a thread reads it more often than this.
const READING_INTERVAL: Duration = Duration::from_secs(5);

/// What a browser gives out to receive alerts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Subscription {
    endpoint: String,
    keys: SubscriptionKeys,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct SubscriptionKeys {
    p256dh: String,
    auth: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Device {
    id: String,
    subscription: Subscription,
}

struct Notifications {
    devices: Vec<Device>,
    /// When each device last read which thread.
    readings: HashMap<String, (String, Instant)>,
    /// A newer alert of a thread replaces the one that is still being sent.
    sending: HashMap<ThreadId, Task<()>>,
}

impl Global for Notifications {}

fn notifications(cx: &mut App) -> &mut Notifications {
    if !cx.has_global::<Notifications>() {
        let devices = KeyValueStore::global(cx)
            .read_kvp(DEVICES_KEY)
            .log_err()
            .flatten()
            .and_then(|saved| serde_json::from_str(&saved).log_err())
            .unwrap_or_default();
        cx.set_global(Notifications {
            devices,
            readings: HashMap::default(),
            sending: HashMap::default(),
        });
    }
    cx.global_mut::<Notifications>()
}

/// Remembers what a device shows, because it needs no alert about that.
pub(crate) fn note_reading(device: String, thread_id: String, cx: &mut App) {
    let now = cx.background_executor().now();
    let readings = &mut notifications(cx).readings;
    readings.retain(|_, (_, read_at)| now.duration_since(*read_at) < READING_INTERVAL * 2);
    readings.insert(device, (thread_id, now));
}

fn last_reading(device: &str, thread_id: ThreadId, cx: &mut App) -> Option<Instant> {
    let (reading, read_at) = notifications(cx).readings.get(device)?;
    (*reading == thread_id.to_key_string()).then_some(*read_at)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Event {
    NeedsApproval,
    Asks,
    Failed,
    Finished,
}

impl Event {
    /// Contains nothing from the thread, because it can appear on a locked screen.
    fn describe(self) -> &'static str {
        match self {
            Event::NeedsApproval => "Needs your approval",
            Event::Asks => "Has a question for you",
            Event::Failed => "Stopped because of a problem",
            Event::Finished => "Finished",
        }
    }
}

fn current_event(thread_id: ThreadId, cx: &App) -> Option<Event> {
    let view = thread_family::open_view(thread_id, cx)?;
    let view = view.read(cx);
    let requests = view.pending_requests(cx);
    if requests.iter().any(|request| request.is_permission()) {
        return Some(Event::NeedsApproval);
    }
    if !requests.is_empty() {
        return Some(Event::Asks);
    }
    match view.managed_status(cx) {
        ManagedThreadStatus::WaitingForInput => Some(Event::Asks),
        ManagedThreadStatus::Failed => Some(Event::Failed),
        ManagedThreadStatus::Idle => Some(Event::Finished),
        ManagedThreadStatus::RunningInBackground
            if !view.background_activity(cx).has_subagents() =>
        {
            Some(Event::Finished)
        }
        _ => None,
    }
}

/// To be called when a thread stopped working or began to wait for the user.
pub(crate) fn thread_needs_attention(thread_id: ThreadId, cx: &mut App) {
    if !AgentSettings::get_global(cx).remote_access {
        return;
    }
    let happened_at = cx.background_executor().now();
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(SETTLING_TIME).await;
        let (event, devices) = cx.update(|cx| {
            (
                current_event(thread_id, cx),
                notifications(cx).devices.clone(),
            )
        });
        let Some(event) = event else { return };
        futures::future::join_all(devices.into_iter().map(|device| {
            let mut cx = cx.clone();
            async move {
                notify_device(device, thread_id, event, happened_at, &mut cx)
                    .await
                    .log_err();
            }
        }))
        .await;
    });
    notifications(cx).sending.insert(thread_id, task);
}

async fn notify_device(
    device: Device,
    thread_id: ThreadId,
    event: Event,
    happened_at: Instant,
    cx: &mut AsyncApp,
) -> Result<()> {
    let is_reading = cx.update(|cx| {
        last_reading(&device.id, thread_id, cx)
            .is_some_and(|read_at| happened_at.duration_since(read_at) < READING_INTERVAL)
    });
    if is_reading {
        // It may have been put away just before this happened. Then it won't read it again.
        cx.background_executor().timer(READING_INTERVAL).await;
        if cx.update(|cx| last_reading(&device.id, thread_id, cx) > Some(happened_at)) {
            return Ok(());
        }
    }
    let mut delays = RETRY_DELAYS.into_iter();
    loop {
        let alert = cx.update(|cx| {
            // The user may have dealt with it in the meantime.
            if current_event(thread_id, cx) != Some(event) {
                return None;
            }
            let store = ThreadMetadataStore::global(cx).read(cx);
            let title = store.display_title(store.entry(thread_id)?).to_string();
            Some(Alert {
                title: truncate_and_trailoff(&title, MAX_TITLE_CHARS),
                body: event.describe(),
                thread: Some(thread_id.to_key_string()),
            })
        });
        let Some(alert) = alert else { return Ok(()) };
        match send(&device, &alert, cx).await {
            Ok(()) => return Ok(()),
            Err(SendError::Gone) => {
                return cx.update(|cx| forget_subscription(&device, cx)).await;
            }
            Err(SendError::Refused(error)) => return Err(error),
            Err(SendError::Unavailable(error)) => match delays.next() {
                Some(delay) => {
                    log::debug!("Trying a remote notification again: {error:#}");
                    cx.background_executor().timer(delay).await;
                }
                None => return Err(error),
            },
        }
    }
}

/// The public key that a browser needs to subscribe.
pub(super) fn public_key(cx: &mut App) -> Result<String> {
    Ok(BASE64.encode(signing_key(cx)?.public_key().as_ref()))
}

pub(super) async fn subscribe(
    device_id: String,
    subscription: Subscription,
    is_new: bool,
    cx: &mut AsyncApp,
) -> Result<()> {
    ensure!(!device_id.is_empty(), "Zed doesn't know this device.");
    let device = Device {
        id: device_id,
        subscription,
    };
    seal_for(&device.subscription, b"").context("This browser's notifications don't work here.")?;
    push_service(&device.subscription)?;
    if is_new {
        // Shows the user what to expect, and finds problems while they can still act on them.
        let alert = Alert {
            title: "Notifications are on".into(),
            body: "You’ll hear when a thread finishes or needs you.",
            thread: None,
        };
        send(&device, &alert, cx).await.map_err(|error| {
            let (SendError::Refused(error) | SendError::Unavailable(error)) = error else {
                return anyhow!("This browser stopped its notifications. Try again.");
            };
            log::error!("Failed to send a test notification: {error:#}");
            anyhow!("Zed couldn't send a notification to this device. Try again later.")
        })?;
    }
    cx.update(|cx| {
        let devices = &mut notifications(cx).devices;
        let is_known = devices
            .iter()
            .any(|other| other.id == device.id && other.subscription == device.subscription);
        if is_known {
            return Task::ready(Ok(()));
        }
        devices.retain(|other| {
            other.id != device.id && other.subscription.endpoint != device.subscription.endpoint
        });
        if devices.len() >= MAX_DEVICES {
            devices.remove(0);
        }
        devices.push(device);
        save_devices(cx)
    })
    .await
}

pub(super) fn unsubscribe(device_id: &str, cx: &mut App) -> Task<Result<()>> {
    notifications(cx)
        .devices
        .retain(|device| device.id != device_id);
    save_devices(cx)
}

fn forget_subscription(gone: &Device, cx: &mut App) -> Task<Result<()>> {
    notifications(cx)
        .devices
        .retain(|device| device.subscription != gone.subscription);
    save_devices(cx)
}

fn save_devices(cx: &mut App) -> Task<Result<()>> {
    let devices = serde_json::to_string(&notifications(cx).devices);
    let store = KeyValueStore::global(cx);
    cx.background_spawn(async move { store.write_kvp(DEVICES_KEY.into(), devices?).await })
}

/// Identifies this Zed to the push services. Replacing it would end all subscriptions.
fn signing_key(cx: &mut App) -> Result<EcdsaKeyPair> {
    struct SigningKey(Vec<u8>);
    impl Global for SigningKey {}

    let random = SystemRandom::new();
    let algorithm = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
    if !cx.has_global::<SigningKey>() {
        let store = KeyValueStore::global(cx);
        let key = match store.read_kvp(SIGNING_KEY)? {
            Some(saved) => BASE64.decode(saved)?,
            None => {
                let key = EcdsaKeyPair::generate_pkcs8(algorithm, &random)
                    .map_err(|_| anyhow!("couldn't create a key for notifications"))?
                    .as_ref()
                    .to_vec();
                let saved = BASE64.encode(&key);
                db::write_and_log(cx, move || async move {
                    store.write_kvp(SIGNING_KEY.into(), saved).await
                });
                key
            }
        };
        cx.set_global(SigningKey(key));
    }
    EcdsaKeyPair::from_pkcs8(algorithm, &cx.global::<SigningKey>().0, &random)
        .map_err(|error| anyhow!("the key for notifications can't be used: {error}"))
}

#[derive(Serialize)]
struct Alert {
    title: String,
    body: &'static str,
    /// The thread that opens with the alert.
    thread: Option<String>,
}

enum SendError {
    /// The device no longer takes alerts.
    Gone,
    Refused(anyhow::Error),
    /// Worth trying again.
    Unavailable(anyhow::Error),
}

async fn send(device: &Device, alert: &Alert, cx: &mut AsyncApp) -> Result<(), SendError> {
    let request = cx
        .update(|cx| build_request(&device.subscription, alert, &signing_key(cx)?))
        .map_err(SendError::Refused)?;
    let client = cx.update(|cx| cx.http_client());
    let response = futures::select_biased! {
        response = client.send(request).fuse() => response.map_err(SendError::Unavailable)?,
        _ = cx.background_executor().timer(SEND_TIMEOUT).fuse() => {
            return Err(SendError::Unavailable(anyhow!("the push service didn't answer")));
        }
    };
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let error = anyhow!("the push service answered {status}");
    Err(match status {
        StatusCode::NOT_FOUND | StatusCode::GONE => SendError::Gone,
        StatusCode::TOO_MANY_REQUESTS => SendError::Unavailable(error),
        _ if status.is_server_error() => SendError::Unavailable(error),
        _ => SendError::Refused(error),
    })
}

fn push_service(subscription: &Subscription) -> Result<Url> {
    let endpoint = Url::parse(&subscription.endpoint)?;
    ensure!(
        endpoint.scheme() == "https",
        "Notifications need a push service that uses HTTPS."
    );
    Ok(endpoint)
}

fn build_request(
    subscription: &Subscription,
    alert: &Alert,
    signing_key: &EcdsaKeyPair,
) -> Result<Request<AsyncBody>> {
    let audience = push_service(subscription)?.origin().ascii_serialization();
    let token = sign_token(&audience, signing_key)?;
    let body = seal_for(subscription, &serde_json::to_vec(alert)?)?;
    let mut request = Request::post(&subscription.endpoint)
        .header(
            "Authorization",
            format!(
                "vapid t={token}, k={}",
                BASE64.encode(signing_key.public_key().as_ref())
            ),
        )
        .header("Content-Type", "application/octet-stream")
        .header("Content-Encoding", "aes128gcm")
        .header("TTL", TIME_TO_LIVE.as_secs().to_string())
        .header("Urgency", "high");
    if let Some(thread) = &alert.thread {
        // Of the alerts that wait for a device to connect, only the last of a thread matters.
        // The service must not learn the thread's ID, and allows 32 characters.
        let hash = digest::digest(&digest::SHA256, thread.as_bytes());
        let topic = hash.as_ref().get(..24).context("the hash is too short")?;
        request = request.header("Topic", BASE64.encode(topic));
    }
    Ok(request.body(body.into())?)
}

/// Proves to the push service that the alert comes from who the browser subscribed to (RFC 8292).
fn sign_token(audience: &str, signing_key: &EcdsaKeyPair) -> Result<String> {
    let header = BASE64.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = BASE64.encode(
        serde_json::json!({
            "aud": audience,
            "exp": (chrono::Utc::now() + TOKEN_LIFETIME).timestamp(),
            // Services want a contact, which must not identify the user.
            "sub": "https://zed.dev",
        })
        .to_string(),
    );
    let token = format!("{header}.{claims}");
    let signature = signing_key
        .sign(&SystemRandom::new(), token.as_bytes())
        .map_err(|_| anyhow!("couldn't sign a notification"))?;
    Ok(format!("{token}.{}", BASE64.encode(signature.as_ref())))
}

fn seal_for(subscription: &Subscription, message: &[u8]) -> Result<Vec<u8>> {
    // Browsers differ in whether they pad these.
    let decode = |key: &str| BASE64.decode(key.trim_end_matches('='));
    let device_key = decode(&subscription.keys.p256dh)?;
    let secret = decode(&subscription.keys.auth)?;
    let random = SystemRandom::new();
    let failed = |_| anyhow!("couldn't encrypt a notification");
    let private_key =
        agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &random).map_err(failed)?;
    let public_key = private_key.compute_public_key().map_err(failed)?;
    let mut salt = [0; 16];
    random.fill(&mut salt).map_err(failed)?;
    agreement::agree_ephemeral(
        private_key,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &device_key),
        |shared| {
            seal(
                shared,
                &device_key,
                public_key.as_ref(),
                &secret,
                salt,
                message,
            )
        },
    )
    .map_err(failed)?
}

/// Encrypts a message as RFC 8291 describes, in a single record of RFC 8188.
fn seal(
    shared: &[u8],
    device_key: &[u8],
    public_key: &[u8],
    secret: &[u8],
    salt: [u8; 16],
    message: &[u8],
) -> Result<Vec<u8>> {
    const RECORD_SIZE: u32 = 4096;
    const LAST_RECORD: u8 = 2;

    let (key, nonce) = message_key(shared, device_key, public_key, secret, &salt)?;
    let mut record = message.to_vec();
    record.push(LAST_RECORD);
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut record)
        .map_err(|_| anyhow!("couldn't encrypt a notification"))?;
    if record.len() > RECORD_SIZE as usize {
        bail!("the notification is too long");
    }
    let mut sealed = salt.to_vec();
    sealed.extend(RECORD_SIZE.to_be_bytes());
    sealed.push(public_key.len().try_into()?);
    sealed.extend(public_key);
    sealed.extend(record);
    Ok(sealed)
}

fn message_key(
    shared: &[u8],
    device_key: &[u8],
    public_key: &[u8],
    secret: &[u8],
    salt: &[u8],
) -> Result<(aead::LessSafeKey, aead::Nonce)> {
    let input: [u8; 32] = derive(
        secret,
        shared,
        &[b"WebPush: info\0", device_key, public_key],
    )?;
    let key: [u8; 16] = derive(salt, &input, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce: [u8; 12] = derive(salt, &input, &[b"Content-Encoding: nonce\0"])?;
    let key = aead::UnboundKey::new(&aead::AES_128_GCM, &key)
        .map_err(|_| anyhow!("couldn't encrypt a notification"))?;
    Ok((
        aead::LessSafeKey::new(key),
        aead::Nonce::assume_unique_for_key(nonce),
    ))
}

fn derive<const LENGTH: usize>(salt: &[u8], input: &[u8], info: &[&[u8]]) -> Result<[u8; LENGTH]> {
    struct Length(usize);
    impl hkdf::KeyType for Length {
        fn len(&self) -> usize {
            self.0
        }
    }

    let mut derived = [0; LENGTH];
    hkdf::Salt::new(hkdf::HKDF_SHA256, salt)
        .extract(input)
        .expand(info, Length(LENGTH))
        .and_then(|output| output.fill(&mut derived))
        .map_err(|_| anyhow!("couldn't derive a key for a notification"))?;
    Ok(derived)
}

/// A browser that receives alerts.
#[cfg(test)]
pub(crate) mod test_device {
    use super::*;

    pub(crate) struct TestDevice {
        private_key: agreement::EphemeralPrivateKey,
        public_key: Vec<u8>,
        secret: [u8; 16],
    }

    impl TestDevice {
        pub(crate) fn new() -> Self {
            let private_key = agreement::EphemeralPrivateKey::generate(
                &agreement::ECDH_P256,
                &SystemRandom::new(),
            )
            .expect("key");
            let public_key = private_key.compute_public_key().expect("public key");
            Self {
                private_key,
                public_key: public_key.as_ref().to_vec(),
                secret: [7; 16],
            }
        }

        pub(crate) fn subscription(&self, endpoint: &str) -> Subscription {
            Subscription {
                endpoint: endpoint.into(),
                keys: SubscriptionKeys {
                    p256dh: BASE64.encode(&self.public_key),
                    auth: BASE64.encode(self.secret),
                },
            }
        }

        /// Reads one alert. The key can't be used again.
        pub(crate) fn open(self, sealed: &[u8]) -> serde_json::Value {
            let (salt, rest) = sealed.split_at(16);
            assert_eq!(rest[..5], [0, 0, 16, 0, 65]);
            let (server_key, record) = rest[5..].split_at(65);
            let message = agreement::agree_ephemeral(
                self.private_key,
                &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, server_key),
                |shared| {
                    let (key, nonce) =
                        message_key(shared, &self.public_key, server_key, &self.secret, salt)
                            .expect("key");
                    let mut record = record.to_vec();
                    key.open_in_place(nonce, aead::Aad::empty(), &mut record)
                        .expect("decrypt")
                        .to_vec()
                },
            )
            .expect("agree");
            let (delimiter, message) = message.split_last().expect("a delimiter");
            assert_eq!(*delimiter, 2);
            serde_json::from_slice(message).expect("json")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example of RFC 8291, with the values of its appendix A.
    #[test]
    fn test_messages_are_encrypted_as_specified() {
        let decode = |value: &str| BASE64.decode(value).expect("base64");
        let sealed = seal(
            &decode("kyrL1jIIOHEzg3sM2ZWRHDRB62YACZhhSlknJ672kSs"),
            &decode(
                "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4",
            ),
            &decode(
                "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8",
            ),
            &decode("BTBZMqHH6r4Tts7J_aSIgg"),
            decode("DGv6ra1nlYgDCS1FRnbzlw").try_into().expect("salt"),
            b"When I grow up, I want to be a watermelon",
        )
        .expect("seal");
        let header = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
        let record =
            "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ";
        assert_eq!(sealed, [decode(header), decode(record)].concat());
    }

    #[test]
    fn test_push_services_can_check_the_sender() {
        let random = SystemRandom::new();
        let algorithm = &signature::ECDSA_P256_SHA256_FIXED_SIGNING;
        let key = EcdsaKeyPair::generate_pkcs8(algorithm, &random).expect("key");
        let key = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &random).expect("key");
        let device = test_device::TestDevice::new();
        let alert = Alert {
            title: "Fix the build".into(),
            body: "Finished",
            thread: Some("secret-id".into()),
        };
        let subscription = device.subscription("https://push.example/device/1");
        let request = build_request(&subscription, &alert, &key).expect("request");

        let header = |name: &str| request.headers()[name].to_str().expect("text").to_string();
        assert_eq!(header("Topic").len(), 32);
        assert_eq!(header("Content-Encoding"), "aes128gcm");
        let authorization = header("Authorization");
        let (token, public_key) = authorization
            .strip_prefix("vapid t=")
            .and_then(|rest| rest.split_once(", k="))
            .expect("a token and a key");
        let (signed, token_signature) = token.rsplit_once('.').expect("a signature");
        signature::UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_FIXED,
            BASE64.decode(public_key).expect("base64"),
        )
        .verify(
            signed.as_bytes(),
            &BASE64.decode(token_signature).expect("base64"),
        )
        .expect("a valid signature");
        let (_, claims) = signed.split_once('.').expect("claims");
        let claims: serde_json::Value =
            serde_json::from_slice(&BASE64.decode(claims).expect("base64")).expect("json");
        assert_eq!(claims["aud"], "https://push.example");

        let insecure = device.subscription("http://push.example/device/1");
        assert!(build_request(&insecure, &alert, &key).is_err());
    }
}
