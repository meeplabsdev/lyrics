use crate::{
    logic::{
        access_token::AccessToken, apresolve::APResolve, device_id::DeviceId, state::SpotifyState,
    },
    ui::artwork_controls::RepeatMode,
    utils::spotify_id_to_gid,
};
use anyhow::{Context, Result, anyhow};
use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::{
    SinkExt, StreamExt,
    stream::{SplitSink, SplitStream},
};
use librespot_protocol::{
    connect::{
        Capabilities, Cluster, ClusterUpdate, Device, DeviceInfo, MemberType, PutStateRequest,
    },
    metadata::Track,
};
use protobuf::{Message, MessageField};
use reqwest::{
    Client,
    header::{AUTHORIZATION, CONTENT_TYPE},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::{net::TcpStream, sync::Mutex};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message as TMessage, client::IntoClientRequest},
};

#[allow(dead_code)]
#[derive(serde::Deserialize, Debug)]
struct DealerMessage {
    #[serde(default)]
    headers: HashMap<String, Value>,
    #[serde(default)]
    payloads: Vec<String>,
    r#type: String,
    #[serde(default)]
    uri: String,
}

pub struct Spotify {
    client: Client,
    token: AccessToken,
    apresolve: APResolve,
    device_id: DeviceId,
    connection: Option<String>,
    stream: Option<Mutex<SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>>>,
    sink: Option<Mutex<SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, TMessage>>>,
    active_device_id: Mutex<String>,
}

impl Spotify {
    pub async fn new(client: Client, token: AccessToken) -> Result<(Self, Cluster)> {
        let apresolve = APResolve::fetch(&client).await?;
        let device_id = DeviceId::new().await?;

        let mut this = Self {
            client,
            token,
            apresolve,
            device_id,
            connection: None,
            stream: None,
            sink: None,
            active_device_id: Mutex::new(String::new()),
        };

        this.init_dealer_socket().await?;
        let initial = this.init_device().await?;

        Ok((this, initial))
    }

    pub async fn set_progress(&self, progress: u32) -> Result<()> {
        self.command(&json!({
            "endpoint": "seek_to",
            "value": progress
        }))
        .await
    }

    pub async fn set_playing(&self, playing: bool) -> Result<()> {
        self.command(&json!({
            "endpoint": match playing {
                true => "resume",
                false => "pause"
            }
        }))
        .await
    }

    pub async fn set_shuffle(&self, shuffle: bool) -> Result<()> {
        self.command(&json!({
            "endpoint": "set_shuffling_context",
            "value": shuffle
        }))
        .await
    }

    pub async fn set_repeat(&self, repeat: RepeatMode) -> Result<()> {
        let (repeat_all, repeat_one) = match repeat {
            RepeatMode::Off => (false, false),
            RepeatMode::All => (true, false),
            RepeatMode::One => (false, true),
        };

        self.command(&json!({
            "endpoint": "set_repeating_context",
            "value": repeat_all
        }))
        .await?;

        self.command(&json!({
            "endpoint": "set_repeating_track",
            "value": repeat_one
        }))
        .await
    }

    pub async fn next_track(&self) -> Result<()> {
        self.command(&json!({
            "endpoint": "skip_next"
        }))
        .await
    }

    pub async fn prev_track(&self) -> Result<()> {
        self.command(&json!({
            "endpoint": "skip_prev"
        }))
        .await
    }

    pub async fn fetch_track(&self, id: String) -> Result<Track> {
        let Some(ref connection_id) = self.connection else {
            return Err(anyhow!("create_device before connection established"));
        };

        let bytes = match cacache::read("./trackcache", &id).await {
            Ok(b) => b,
            Err(_) => {
                let res = self
                    .client
                    .get(format!(
                        "https://spclient.wg.spotify.com/metadata/4/track/{}",
                        spotify_id_to_gid(&id)?
                    ))
                    .header(
                        AUTHORIZATION,
                        format!("{} {}", self.token.token_type, self.token.access_token),
                    )
                    .header("X-Spotify-Connection-Id", connection_id)
                    .header(CONTENT_TYPE, "application/protobuf")
                    .send()
                    .await?
                    .error_for_status()?;

                let data = res.bytes().await?.to_vec();
                cacache::write("./trackcache", &id, &data).await?;

                data
            }
        };

        Ok(Track::parse_from_bytes(&bytes)?)
    }

    pub async fn _next_msg(&self) -> Result<String> {
        let Some(ref stream) = self.stream else {
            return Err(anyhow!("no available stream"));
        };

        Ok(stream
            .lock()
            .await
            .next()
            .await
            .context("no message on stream")??
            .into_text()?
            .as_str()
            .to_string())
    }

    /// processes websocket messages
    pub async fn process(&self, msg: &str, state: &mut SpotifyState) -> Result<()> {
        let msg = serde_json::from_str::<DealerMessage>(msg)?;

        match msg {
            // DealerMessage { r#type, .. } if r#type == "pong" => paris::info!("pong"),
            DealerMessage { payloads, uri, .. } if uri == "hm://connect-state/v1/cluster" => {
                for payload in payloads {
                    let bytes = BASE64_STANDARD.decode(payload)?;
                    let update = ClusterUpdate::parse_from_bytes(&bytes)?;

                    let mut adi = self.active_device_id.lock().await;
                    *adi = update.cluster.active_device_id.clone();
                    state.update_cluster(update).await?;
                }
            }
            _ => {}
        };

        Ok(())
    }

    /// call every 30 seconds to maintain connection
    pub async fn ping(&self) -> Result<()> {
        let Some(ref sink) = self.sink else {
            return Err(anyhow!("no available stream"));
        };

        // paris::info!("ping!");
        sink.lock()
            .await
            .send(TMessage::Text("{\"type\":\"ping\"}".into()))
            .await?;

        Ok(())
    }

    async fn command<T: Serialize + ?Sized>(&self, command: &T) -> Result<()> {
        let Some(ref connection_id) = self.connection else {
            return Err(anyhow!("command before connection established"));
        };

        let res = self
            .client
            .post(format!(
                "{}connect-state/v1/player/command/from/{}/to/{}",
                self.apresolve
                    .spclient()
                    .context("no available spclient")?
                    .as_str(),
                self.device_id,
                self.active_device_id.lock().await
            ))
            .header(
                AUTHORIZATION,
                format!("{} {}", self.token.token_type, self.token.access_token),
            )
            .header("X-Spotify-Connection-Id", connection_id)
            .header(CONTENT_TYPE, "application/protobuf")
            .json(&json!({
                "command": command
            }))
            .send()
            .await?
            .error_for_status()?;

        Ok(())
    }

    async fn init_dealer_socket(&mut self) -> Result<()> {
        let mut url = self
            .apresolve
            .dealerg2()
            .context("no available dealerg2")?
            .to_owned();

        url.query_pairs_mut()
            .append_pair("access_token", &self.token.access_token.clone());

        let req = url.as_str().into_client_request()?;
        let (stream, _) = connect_async(req).await?;
        let (sink, mut stream) = stream.split();
        let msg = serde_json::from_str::<DealerMessage>(
            stream
                .next()
                .await
                .context("no message on stream")??
                .into_text()?
                .as_str(),
        )?;

        self.connection = Some(
            msg.headers
                .get("Spotify-Connection-Id")
                .context("message did not have Spotify-Connection-Id")?
                .as_str()
                .context("Spotify-Connection-Id was found but not a string")?
                .to_string(),
        );

        paris::log!("Connected with id {:?}", self.connection);
        self.stream = Some(Mutex::new(stream));
        self.sink = Some(Mutex::new(sink));

        Ok(())
    }

    async fn init_device(&mut self) -> Result<Cluster> {
        let Some(ref connection_id) = self.connection else {
            return Err(anyhow!("create_device before connection established"));
        };

        let mut caps = Capabilities::new();
        caps.can_be_player = false;
        caps.hidden = true;
        caps.needs_full_player_state = true;

        let mut info = DeviceInfo::new();
        info.capabilities = MessageField::some(caps);

        let mut device = Device::new();
        device.device_info = MessageField::some(info);

        let mut req = PutStateRequest::new();
        req.device = MessageField::some(device);
        req.member_type = MemberType::CONNECT_STATE.into();

        let res = self
            .client
            .put(format!(
                "{}connect-state/v1/devices/{}",
                self.apresolve
                    .spclient()
                    .context("no available spclient")?
                    .as_str(),
                self.device_id
            ))
            .header(
                AUTHORIZATION,
                format!("{} {}", self.token.token_type, self.token.access_token),
            )
            .header("X-Spotify-Connection-Id", connection_id)
            .header(CONTENT_TYPE, "application/protobuf")
            .body(req.write_to_bytes()?)
            .send()
            .await?
            .error_for_status()?;

        let cluster = Cluster::parse_from_bytes(&res.bytes().await?)?;
        let mut adi = self.active_device_id.lock().await;
        *adi = cluster.active_device_id.clone();

        Ok(cluster)
    }
}
