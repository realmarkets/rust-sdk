use std::{
    collections::HashMap,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use futures_util::{
    SinkExt, Stream, StreamExt,
    stream::{SplitSink, SplitStream, unfold},
};
use json::Value;
#[allow(unused_imports)]
use json::prelude::*;
use rust_decimal::Decimal;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message;

use crate::{
    error::{Error, IndexerResult},
    types::*,
};

pub(crate) type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
type WsSink = SplitSink<WsStream, Message>;
type WsRead = SplitStream<WsStream>;

/// Cloneable, interior-mutable write half of the WebSocket, shared between the
/// [`StreamHandle`] (subscribe/unsubscribe) and the [`MultiplexStream`] (pong/close).
/// Serializes concurrent writes behind a single lock so both can send from separate tasks.
#[derive(Clone)]
struct SharedSink(Arc<Mutex<WsSink>>);

impl SharedSink {
    fn new(sink: WsSink) -> Self {
        return Self(Arc::new(Mutex::new(sink)));
    }

    async fn send(&self, message: Message) -> IndexerResult<()> {
        self.0.lock().await.send(message).await?;
        return Ok(());
    }

    async fn close(&self) -> IndexerResult<()> {
        self.0.lock().await.close().await?;
        return Ok(());
    }
}

/// Connect-time settings for [`crate::Client::connect_multiplex_stream`].
///
/// The endpoint takes no subscription filters: a connection opens with no topics, and
/// [`StreamHandle::subscribe`] adds them afterwards as [`Topic`]s.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct StreamParams {
    /// When `true`, the server sends periodic heartbeat frames to keep the connection alive.
    pub heartbeat: Option<bool>,
}

/// Markets a market-scoped [`Topic`] watches.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Markets(Vec<String>);

impl Markets {
    pub fn new(v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        return Self(v.into_iter().map(|i| i.into()).collect());
    }
}

/// Accounts an account-scoped [`Topic`] watches.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Accounts(Vec<String>);

impl Accounts {
    pub fn new(v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        return Self(v.into_iter().map(|i| i.into()).collect());
    }
}

/// Markets and/or accounts a two-dimensional [`Topic`] watches. Whether the two combine as
/// OR or AND is fixed per topic — see the variant docs on [`Topic`]. Leaving one dimension
/// empty scopes by the other alone.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Scope {
    market_ids: Vec<String>,
    account_ids: Vec<String>,
}

impl Scope {
    pub fn new() -> Self {
        return Self::default();
    }

    pub fn markets(mut self, v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.market_ids = v.into_iter().map(|i| i.into()).collect();
        self
    }

    pub fn accounts(mut self, v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.account_ids = v.into_iter().map(|i| i.into()).collect();
        self
    }
}

/// Accounts the [`Topic::Accounts`] topic watches, named by account id, by account-object
/// id, or by both.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AccountScope {
    account_ids: Vec<String>,
    account_object_ids: Vec<String>,
}

impl AccountScope {
    pub fn new() -> Self {
        return Self::default();
    }

    pub fn ids(mut self, v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.account_ids = v.into_iter().map(|i| i.into()).collect();
        self
    }

    pub fn object_ids(mut self, v: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.account_object_ids = v.into_iter().map(|i| i.into()).collect();
        self
    }
}

/// One subscribable topic. Pass any number of these to [`StreamHandle::subscribe`] under a
/// single tag; [`StreamHandle::unsubscribe`] then removes exactly that tag's topics.
///
/// The scope type states how each topic may be filtered, and the variant docs state how the
/// two dimensions combine when a [`Scope`] carries both.
#[derive(Debug, Clone, PartialEq)]
pub enum Topic {
    /// Incremental depth updates for the given markets.
    MarketDepthDiff(Markets),
    /// Ticker updates for the given markets.
    MarketTicker(Markets),
    /// Funding-rate estimates and settlements for the given markets.
    FundingRates(Markets),

    /// Order lifecycle events matching the market **or** any listed account.
    OrderEvents(Scope),
    /// Full order snapshots matching the market **or** any listed account.
    Orders(Scope),
    /// Trades matching the market **or** any listed account.
    Trades(Scope),
    /// Positions matching the market **or** any listed account.
    Positions(Scope),
    /// Fills matching the market **or** any listed account.
    Fills(Scope),
    /// Margin-mode changes matching the market **or** any listed account.
    MarginModeUpdated(Scope),

    /// Balance updates for any combination of the listed markets **and** accounts,
    /// capped by the server at 100 combined pairs.
    AccountBalanceUpdated(Scope),
    /// Funding payments for any combination of the listed markets **and** accounts,
    /// capped by the server at 100 combined pairs.
    FundingPayments(Scope),

    /// Account updates for the given accounts.
    Accounts(AccountScope),
    /// Deposits credited to the given accounts.
    Deposits(Accounts),
    /// Withdrawals debited from the given accounts.
    Withdrawals(Accounts),
    /// Liquidation rounds on the given accounts, one event per market of a round.
    Liquidations(Accounts),
    /// Account events feed entries (deposits, withdrawal steps, finished liquidations) of the
    /// given accounts.
    AccountEvents(Accounts),
}

impl Topic {
    /// Folds this topic's ids into the flat wire payload. Two topics of the same kind under
    /// one tag union their id lists rather than the later replacing the earlier.
    fn apply(self, f: &mut Filters) {
        match self {
            Topic::MarketDepthDiff(m) => f.market_depth_diff_market_ids.extend(m.0),
            Topic::MarketTicker(m) => f.market_ticker_market_ids.extend(m.0),
            Topic::FundingRates(m) => f.funding_rates_market_ids.extend(m.0),
            Topic::OrderEvents(s) => {
                f.order_events_market_ids.extend(s.market_ids);
                f.order_events_account_ids.extend(s.account_ids);
            }
            Topic::Orders(s) => {
                f.orders_market_ids.extend(s.market_ids);
                f.orders_account_ids.extend(s.account_ids);
            }
            Topic::Trades(s) => {
                f.trades_market_ids.extend(s.market_ids);
                f.trades_account_ids.extend(s.account_ids);
            }
            Topic::Positions(s) => {
                f.positions_market_ids.extend(s.market_ids);
                f.positions_account_ids.extend(s.account_ids);
            }
            Topic::Fills(s) => {
                f.fills_market_ids.extend(s.market_ids);
                f.fills_account_ids.extend(s.account_ids);
            }
            Topic::MarginModeUpdated(s) => {
                f.margin_mode_updated_market_ids.extend(s.market_ids);
                f.margin_mode_updated_account_ids.extend(s.account_ids);
            }
            Topic::AccountBalanceUpdated(s) => {
                f.account_balance_updated_market_ids.extend(s.market_ids);
                f.account_balance_updated_account_ids.extend(s.account_ids);
            }
            Topic::FundingPayments(s) => {
                f.funding_payments_market_ids.extend(s.market_ids);
                f.funding_payments_account_ids.extend(s.account_ids);
            }
            Topic::Accounts(a) => {
                f.accounts_account_ids.extend(a.account_ids);
                f.accounts_account_object_ids.extend(a.account_object_ids);
            }
            Topic::Deposits(a) => f.deposits_account_ids.extend(a.0),
            Topic::Withdrawals(a) => f.withdrawals_account_ids.extend(a.0),
            Topic::Liquidations(a) => f.liquidations_account_ids.extend(a.0),
            Topic::AccountEvents(a) => f.account_events_account_ids.extend(a.0),
        }
    }
}

/// Flat `WsSubscribeRequest` payload: one `{topic}_market_ids` / `{topic}_account_ids` field
/// per scoped dimension, each an empty-skipped JSON array. Built by folding [`Topic`]s.
#[derive(Debug, Default, Clone, Serialize)]
struct Filters {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    market_depth_diff_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    market_ticker_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    order_events_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    order_events_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    orders_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    orders_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    trades_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    trades_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    positions_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    positions_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fills_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    fills_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    accounts_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    accounts_account_object_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    margin_mode_updated_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    margin_mode_updated_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    account_balance_updated_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    account_balance_updated_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    deposits_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    funding_payments_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    funding_payments_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    funding_rates_market_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    withdrawals_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    liquidations_account_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    account_events_account_ids: Vec<String>,
}

impl Filters {
    fn from_topics(topics: impl IntoIterator<Item = Topic>) -> Self {
        let mut filters = Self::default();
        for topic in topics {
            topic.apply(&mut filters);
        }
        return filters;
    }
}

impl StreamParams {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn heartbeat(mut self, v: bool) -> Self {
        self.heartbeat = Some(v);
        self
    }

    /// Connect-time query string. Every `f[...]` subscription filter was removed from the
    /// endpoint; filters now travel only in a `Subscribe` frame, so `heartbeat` is all that
    /// remains here.
    pub(crate) fn to_query_string(&self) -> String {
        return match self.heartbeat {
            Some(v) => format!("heartbeat={}", v),
            None => String::new(),
        };
    }
}

/// read pump backing [`MultiplexStream`]: yields data events and control frames, answers ping
/// frames via `sink`, and ends on a clean close; a transport or parse error is the final item.
fn message_stream(
    read: WsRead,
    sink: SharedSink,
) -> impl Stream<Item = IndexerResult<StreamMessage>> + Send {
    unfold((read, sink, false), |(mut read, sink, done)| async move {
        if done {
            return None;
        }
        while let Some(msg) = read.next().await {
            match msg {
                Ok(Message::Text(text)) => {
                    let parsed = parse_stream_message(&text);
                    let done = parsed.is_err();
                    return Some((parsed, (read, sink, done)));
                }
                Ok(Message::Close(_)) => return None,
                Ok(Message::Ping(data)) => {
                    if let Err(e) = sink.send(Message::Pong(data)).await {
                        return Some((Err(e), (read, sink, true)));
                    }
                }
                Ok(_) => {}
                Err(e) => return Some((Err(e.into()), (read, sink, true))),
            }
        }
        None
    })
}

/// Read the next item from `stream`, or return [`Error::StreamIdle`] if none arrives within
/// `timeout`. Any frame resets the clock, so `timeout` is the longest tolerated idle gap.
async fn next_or_idle<T>(
    stream: &mut (impl Stream<Item = IndexerResult<T>> + Unpin),
    timeout: Duration,
) -> IndexerResult<Option<T>> {
    match tokio::time::timeout(timeout, stream.next()).await {
        Ok(next) => return next.transpose(),
        Err(_) => return Err(Error::StreamIdle { timeout }),
    }
}

/// Shared record of the *desired* dynamic subscriptions on a connection, keyed by tag.
///
/// Mutated on `subscribe`/`unsubscribe` before the frame is sent, so it reflects intent even
/// if the socket is already dead — which is exactly what [`StreamHandle::subscriptions`] hands
/// back to replay onto a fresh connection after a reconnect.
#[derive(Clone, Default)]
struct SubscriptionRegistry(Arc<std::sync::Mutex<HashMap<String, Vec<Topic>>>>);

impl SubscriptionRegistry {
    fn record(&self, tag: String, topics: Vec<Topic>) {
        self.0.lock().unwrap().insert(tag, topics);
    }

    fn forget(&self, tag: &str) {
        self.0.lock().unwrap().remove(tag);
    }

    fn snapshot(&self) -> Vec<(String, Vec<Topic>)> {
        return self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(t, f)| (t.clone(), f.clone()))
            .collect();
    }
}

/// Cloneable send-half of a bidirectional multiplex stream.
///
/// Obtained from [`crate::Client::connect_multiplex_stream`] alongside a [`MultiplexStream`].
/// Adds or removes dynamic subscriptions on a live connection without reconnecting. Because
/// it shares the underlying socket via an internal lock, a handle can be cloned and moved
/// into a task separate from the one reading the [`MultiplexStream`].
///
/// The handle also tracks its active subscriptions; after a disconnect, feed
/// [`subscriptions`](StreamHandle::subscriptions) — or the whole handle — to
/// [`crate::Client::reconnect_multiplex_stream`] to replay them onto a fresh connection.
#[derive(Clone)]
pub struct StreamHandle {
    sink: SharedSink,
    registry: SubscriptionRegistry,
}

impl StreamHandle {
    /// Add `topics` to this connection under `tag`, which [`unsubscribe`](Self::unsubscribe)
    /// later removes as a unit. Re-using a `tag` replaces its topics. The subscription is
    /// recorded for replay before the frame is sent.
    ///
    /// Fire-and-send: returns once the frame is written. Observe the resulting
    /// [`ControlMessage::SubscribeAck`] or [`ControlMessage::SubscribeError`], matched by
    /// `tag`, on the [`MultiplexStream`] read half.
    ///
    /// ```rust,no_run
    /// # use indexer_api::{Scope, StreamHandle, Topic};
    /// # async fn f(handle: StreamHandle, market: &str, account: &str) -> indexer_api::IndexerResult<()> {
    /// handle.subscribe("mine", [
    ///     Topic::Orders(Scope::new().markets([market]).accounts([account])),
    ///     Topic::Positions(Scope::new().accounts([account])),
    /// ]).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn subscribe(
        &self,
        tag: impl Into<String>,
        topics: impl IntoIterator<Item = Topic>,
    ) -> IndexerResult<()> {
        let tag = tag.into();
        let topics: Vec<Topic> = topics.into_iter().collect();
        let frame = build_subscribe_frame(&tag, topics.clone())?;
        self.registry.record(tag, topics);
        return self.sink.send(Message::Text(frame.into())).await;
    }

    /// Remove the subscription previously added under `tag`, dropping it from the replay set.
    /// Fire-and-send; observe
    /// [`ControlMessage::UnsubscribeAck`]/[`ControlMessage::UnsubscribeError`] on the read half.
    pub async fn unsubscribe(&self, tag: impl Into<String>) -> IndexerResult<()> {
        let tag = tag.into();
        let frame = build_unsubscribe_frame(&tag)?;
        self.registry.forget(&tag);
        return self.sink.send(Message::Text(frame.into())).await;
    }

    /// Snapshot of the currently-desired subscriptions as `(tag, topics)` pairs. Replay these
    /// onto a new connection after a reconnect (or pass this handle to
    /// [`crate::Client::reconnect_multiplex_stream`], which does it for you).
    pub fn subscriptions(&self) -> Vec<(String, Vec<Topic>)> {
        return self.registry.snapshot();
    }
}

/// Read-half of a bidirectional multiplex stream.
///
/// Obtained from [`crate::Client::connect_multiplex_stream`]. Implements [`futures_util::Stream`],
/// so it drops into `StreamExt` combinators and `tokio::select!`;
/// [`next_message`](MultiplexStream::next_message) remains for simple loops. WebSocket ping frames
/// are answered automatically.
pub struct MultiplexStream {
    inner: Pin<Box<dyn Stream<Item = IndexerResult<StreamMessage>> + Send>>,
    sink: SharedSink,
}

impl MultiplexStream {
    pub(crate) fn from_socket(ws: WsStream) -> (StreamHandle, MultiplexStream) {
        let (sink, read) = ws.split();
        let sink = SharedSink::new(sink);
        let handle = StreamHandle {
            sink: sink.clone(),
            registry: SubscriptionRegistry::default(),
        };
        let inner = Box::pin(message_stream(read, sink.clone()));
        return (handle, MultiplexStream { inner, sink });
    }

    /// Receive the next frame: a data event ([`StreamMessage::Event`]) or a server control
    /// message ([`StreamMessage::Control`]). Returns `None` once the connection has closed.
    pub async fn next_message(&mut self) -> IndexerResult<Option<StreamMessage>> {
        return self.next().await.transpose();
    }

    /// Like [`next_message`](MultiplexStream::next_message) but returns [`Error::StreamIdle`] if no
    /// frame arrives within `timeout` — an app-level liveness watchdog for a wedged connection.
    ///
    /// Pair it with `heartbeat(true)` so an otherwise-quiet connection still ticks, and size
    /// `timeout` at ~2–3× the server heartbeat interval (`HealthInfo.stream.heartbeat_interval_secs`
    /// from `/health`). Idle folds into the error channel, so it flows through the same reconnect
    /// path as a disconnect.
    pub async fn next_message_timeout(
        &mut self,
        timeout: Duration,
    ) -> IndexerResult<Option<StreamMessage>> {
        return next_or_idle(self, timeout).await;
    }

    /// Close the WebSocket connection.
    pub async fn close(self) -> IndexerResult<()> {
        return self.sink.close().await;
    }
}

impl Stream for MultiplexStream {
    type Item = IndexerResult<StreamMessage>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        return self.get_mut().inner.as_mut().poll_next(cx);
    }
}

// typed frame instead of Value mutation: serde_json's and sonic's Value/Map
// mutation APIs differ, a plain Serialize struct works with both backends
#[derive(Serialize)]
struct SubscribeFrame<'a> {
    n: &'static str,
    d: SubscribeData<'a>,
}

#[derive(Serialize)]
struct SubscribeData<'a> {
    tag: &'a str,
    #[serde(flatten)]
    filters: Filters,
}

fn build_subscribe_frame(
    tag: &str,
    topics: impl IntoIterator<Item = Topic>,
) -> IndexerResult<String> {
    let frame = SubscribeFrame {
        n: "Subscribe",
        d: SubscribeData {
            tag,
            filters: Filters::from_topics(topics),
        },
    };
    return Ok(json::to_string(&frame)?);
}

fn build_unsubscribe_frame(tag: &str) -> IndexerResult<String> {
    let frame = json::json!({ "n": "Unsubscribe", "d": { "tag": tag } });
    return Ok(json::to_string(&frame)?);
}

fn parse_stream_message(text: &str) -> IndexerResult<StreamMessage> {
    let value: Value = json::from_str(text)?;
    let name = value.get("n").and_then(|v| v.as_str()).unwrap_or_default();
    if let Some(control) = parse_control_message(name, &value)? {
        return Ok(StreamMessage::Control(control));
    }
    // re-parse from the source text: StreamEvent's deserializer borrows its keys, which
    // requires a string input rather than the owned Value peeked above.
    let event: StreamEvent = json::from_str(text)?;
    return Ok(StreamMessage::Event(event));
}

/// control-message names are reserved and never collide with data-event names, so any
/// unrecognized `n` falls through to data-event parsing.
fn parse_control_message(name: &str, value: &Value) -> IndexerResult<Option<ControlMessage>> {
    let data = || value.get("d").cloned().unwrap_or_default();
    let control = match name {
        "Heartbeat" => {
            let timestamp_ms = json::from_value(value.get("t_ms").cloned().unwrap_or_default())?;
            ControlMessage::Heartbeat { timestamp_ms }
        }
        "ConnectionAborted" => ControlMessage::ConnectionAborted(json::from_value(data())?),
        "SubscribeAck" => {
            let d: TagPayload = json::from_value(data())?;
            ControlMessage::SubscribeAck { tag: d.tag }
        }
        "SubscribeError" => {
            let d: TagMessagePayload = json::from_value(data())?;
            ControlMessage::SubscribeError {
                tag: d.tag,
                message: d.message,
            }
        }
        "UnsubscribeAck" => {
            let d: TagPayload = json::from_value(data())?;
            ControlMessage::UnsubscribeAck { tag: d.tag }
        }
        "UnsubscribeError" => {
            let d: TagMessagePayload = json::from_value(data())?;
            ControlMessage::UnsubscribeError {
                tag: d.tag,
                message: d.message,
            }
        }
        "ProtocolError" => {
            let d: MessagePayload = json::from_value(data())?;
            ControlMessage::ProtocolError { message: d.message }
        }
        _ => return Ok(None),
    };
    return Ok(Some(control));
}

#[derive(Deserialize)]
struct TagPayload {
    tag: String,
}

#[derive(Deserialize)]
struct TagMessagePayload {
    tag: String,
    message: String,
}

#[derive(Deserialize)]
struct MessagePayload {
    message: String,
}

/// WebSocket stream event wrapper.
///
/// `state_version` is populated for data events but absent for out-of-band control
/// frames (`Heartbeat`, `ConnectionAborted`).
///
/// Events carry no subscription tag: on a multiplex connection a single `Orders` (or `Trades`,
/// …) event does not say which `subscribe` tag matched it. Route it by its payload instead —
/// `data`'s `market_id` / `account_id` — not by tag. Tags exist only to correlate
/// subscribe/unsubscribe acks ([`ControlMessage`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamEvent {
    /// Event name/type
    pub name: String,

    /// Node state version (`node_state_version`, a decimal serialized as a string), monotonic
    /// across the node's state. Use it to reconcile a REST snapshot against the live feed:
    /// apply events whose `state_version` is newer than the snapshot. The value is **not**
    /// zero-padded, so order two versions by length first and only then lexically — a plain
    /// string comparison puts `"9999"` above `"10000"`. `None` for control frames.
    pub state_version: Option<String>,

    /// Timestamp in milliseconds since the Unix epoch
    pub timestamp_ms: u64,

    /// Version
    pub version: u32,

    /// Event data, dispatched by event name
    pub data: StreamEventData,
}

impl<'de> Deserialize<'de> for StreamEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StreamEventVisitor;

        impl<'de> Visitor<'de> for StreamEventVisitor {
            type Value = StreamEvent;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "a stream event object with fields n, t_ms, v, d (and sv for data events)",
                )
            }

            fn visit_map<A>(self, mut map: A) -> Result<StreamEvent, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut name: Option<String> = None;
                let mut state_version: Option<String> = None;
                let mut timestamp_ms: Option<u64> = None;
                let mut version: Option<u32> = None;
                let mut data_raw: Option<Value> = None;

                while let Some(key) = map.next_key::<&str>()? {
                    match key {
                        "n" => name = Some(map.next_value()?),
                        "sv" => state_version = Some(map.next_value()?),
                        "t_ms" => timestamp_ms = Some(map.next_value()?),
                        "v" => version = Some(map.next_value()?),
                        "d" => data_raw = Some(map.next_value()?),
                        _ => {
                            let _ = map.next_value::<Value>()?;
                        }
                    }
                }

                let name = name.ok_or_else(|| de::Error::missing_field("n"))?;
                let timestamp_ms = timestamp_ms.ok_or_else(|| de::Error::missing_field("t_ms"))?;
                let version = version.ok_or_else(|| de::Error::missing_field("v"))?;
                let data_raw = data_raw.ok_or_else(|| de::Error::missing_field("d"))?;

                let data = deserialize_event_data(&name, data_raw).map_err(de::Error::custom)?;

                Ok(StreamEvent {
                    name,
                    state_version,
                    timestamp_ms,
                    version,
                    data,
                })
            }
        }

        deserializer.deserialize_map(StreamEventVisitor)
    }
}

fn deserialize_event_data(event_name: &str, raw: Value) -> Result<StreamEventData, json::Error> {
    let name_lower = event_name.to_ascii_lowercase();
    match name_lower.as_str() {
        "marketdepthdiff" | "market_depth_diff" => {
            json::from_value(raw).map(StreamEventData::MarketDepthDiff)
        }
        "marketticker" | "market_ticker" => {
            json::from_value(raw).map(StreamEventData::MarketTicker)
        }
        "orderplaced" | "order_placed" | "orders" | "orderevents" | "order_events" => {
            json::from_value(raw).map(StreamEventData::Order)
        }
        "orderupdated" | "order_updated" => json::from_value(raw).map(StreamEventData::OrderUpdate),
        "orderterminated" | "order_terminated" => {
            json::from_value(raw).map(StreamEventData::OrderTerminated)
        }
        "tradeexecuted" | "trade_executed" | "trades" => {
            json::from_value(raw).map(StreamEventData::Trade)
        }
        "position" | "positions" => json::from_value(raw).map(StreamEventData::Position),
        "positionremoved" | "position_removed" => {
            json::from_value(raw).map(StreamEventData::PositionRemoved)
        }
        "fillcreated" | "fill_created" | "fills" => {
            json::from_value(raw).map(StreamEventData::Fill)
        }
        "account" | "accounts" => json::from_value(raw).map(StreamEventData::Account),
        "marginmodeupdated" | "margin_mode_updated" => {
            json::from_value(raw).map(StreamEventData::MarginMode)
        }
        "accountbalanceupdated" | "account_balance_updated" => {
            json::from_value(raw).map(StreamEventData::BalanceUpdate)
        }
        "deposit" | "deposits" => json::from_value(raw).map(StreamEventData::Deposit),
        "withdrawal" | "withdrawals" => json::from_value(raw).map(StreamEventData::Withdrawal),
        "fundingpayment" | "funding_payment" | "fundingpayments" | "funding_payments" => {
            json::from_value(raw).map(StreamEventData::FundingPayment)
        }
        "fundingrate" | "funding_rate" | "fundingrates" | "funding_rates" => {
            json::from_value(raw).map(StreamEventData::FundingRate)
        }
        "liquidation" | "liquidations" => json::from_value(raw).map(StreamEventData::Liquidation),
        "accountevent" | "account_event" | "accountevents" | "account_events" => {
            json::from_value(raw).map(StreamEventData::AccountEvent)
        }
        "heartbeat" => Ok(StreamEventData::Heartbeat),
        "connectionaborted" | "connection_aborted" => {
            json::from_value(raw).map(StreamEventData::ConnectionAborted)
        }
        _ => Ok(StreamEventData::Unknown(raw)),
    }
}

/// The different types of events that can be received from the stream
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum StreamEventData {
    /// Full order snapshot (`Orders`) or new order (`OrderPlaced`)
    Order(Order),

    /// Incremental order update (`OrderUpdated`) carrying only the mutated fields
    OrderUpdate(OrderUpdate),

    /// Order(s) terminated — final lifecycle event for one or more orders
    OrderTerminated(OrderTerminated),

    /// Trade event
    Trade(Trade),

    /// Position update
    Position(Position),

    /// Retirement of a pending position that never opened (`PositionRemoved`)
    PositionRemoved(PositionRemoved),

    /// Fill event
    Fill(Fill),

    /// Market depth differential
    MarketDepthDiff(MarketDepthDiff),

    /// Market ticker update
    MarketTicker(MarketTicker),

    /// Account update
    Account(Account),

    /// Margin mode update
    MarginMode(MarginMode),

    /// Balance update
    BalanceUpdate(BalanceUpdate),

    /// Deposit event
    Deposit(Deposit),

    /// Withdrawal event
    Withdrawal(Withdrawal),

    /// Funding payment event
    FundingPayment(FundingPayment),

    /// Funding rate of one market at one estimator crank: an estimate or a settlement
    FundingRate(FundingRate),

    /// One market of one liquidation round (`Liquidation`)
    Liquidation(Liquidation),

    /// One entry of the account events feed (`AccountEvent`)
    AccountEvent(AccountEventEnvelope),

    /// Server-emitted liveness signal (sent when the connection was opened with `heartbeat=true`)
    Heartbeat,

    /// Server-emitted termination notice — sent immediately before the socket is closed
    ConnectionAborted(ConnectionAborted),

    /// Unknown event type - raw JSON value
    Unknown(Value),
}

/// A frame received from the multiplex WebSocket stream (`connect_multiplex_stream`).
///
/// The server multiplexes two envelope shapes onto one connection: data events
/// (`WsEvent`, carrying a `state_version`) and out-of-band control messages
/// (`WsMessage`, which carry none). Returned by [`MultiplexStream::next_message`].
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum StreamMessage {
    /// A data event carrying a payload and a `state_version`.
    Event(StreamEvent),

    /// A server-emitted control message (subscription ack/error, heartbeat, or abort).
    Control(ControlMessage),
}

/// Out-of-band control messages emitted by the server on a multiplex stream.
///
/// The tagged ack/error variants echo the `tag` from the originating `Subscribe`/
/// `Unsubscribe`; correlate on `tag` to learn whether a dynamic subscription applied.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum ControlMessage {
    /// Liveness signal, emitted only when the connection was opened with `heartbeat=true`.
    /// `timestamp_ms` is the server time the heartbeat was produced (the envelope `t_ms`),
    /// useful for advancing a clock on an otherwise-idle connection.
    Heartbeat { timestamp_ms: u64 },

    /// Termination notice, sent immediately before the socket is closed. Branch on
    /// [`ConnectionAborted::error_type`], not the human-readable message.
    ConnectionAborted(ConnectionAborted),

    /// The `Subscribe` for this `tag` is live; no matching event after this ack is missed.
    SubscribeAck { tag: String },

    /// The `Subscribe` for this `tag` was rejected; prior subscriptions are unchanged.
    SubscribeError { tag: String, message: String },

    /// The `Unsubscribe` for this `tag` was applied.
    UnsubscribeAck { tag: String },

    /// The `Unsubscribe` for this `tag` was rejected — the tag was not active.
    UnsubscribeError { tag: String, message: String },

    /// A client frame could not be parsed at all; carries no `tag`. The connection stays open.
    ProtocolError { message: String },
}

/// Incremental order-update payload (`OrderUpdated`).
///
/// Only carries the fields that may change after placement — for the full state, subscribe
/// to `Orders` events instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderUpdate {
    #[serde(alias = "i")]
    pub id: String,
    #[serde(alias = "ci")]
    pub client_order_id: Option<String>,
    /// Empty when served by an indexer predating the field
    #[serde(default, alias = "a")]
    pub account_id: String,
    #[serde(alias = "m")]
    pub market_id: String,
    #[serde(alias = "fq")]
    pub filled_quantity: Decimal,
    #[serde(alias = "rq")]
    pub remaining_quantity: Decimal,
    #[serde(alias = "sq")]
    pub stopped_quantity: Decimal,
    #[serde(alias = "afp")]
    pub average_filled_price: Decimal,
    #[serde(alias = "ov")]
    pub order_value: Option<Decimal>,
    #[serde(alias = "fov")]
    pub filled_order_value: Decimal,
    #[serde(alias = "ua_ms")]
    pub updated_at_ms: u64,
    #[serde(alias = "st")]
    pub status: OrderStatus,
    #[serde(alias = "er")]
    pub error: Option<OrderError>,
    /// The sequencer transaction that updated the order. An update at block start (a
    /// conditional trigger, say) carries the block-start hash, which blocks with the same
    /// checkpoints share, so it does not identify one block.
    #[serde(alias = "stx")]
    pub sequencer_tx_hash: String,
}

/// Terminal-lifecycle event covering one or more orders (`OrderTerminated`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderTerminated {
    #[serde(alias = "i")]
    pub order_ids: Vec<String>,
    #[serde(alias = "ci")]
    pub conditional_order_ids: Vec<String>,
    /// Owning account per entry in `order_ids`. Empty when served by an indexer
    /// predating the field
    #[serde(default, alias = "a")]
    pub account_ids: Vec<String>,
    #[serde(alias = "m")]
    pub market_id: String,
    #[serde(alias = "ua_ms")]
    pub updated_at_ms: u64,
    #[serde(alias = "st")]
    pub status: OrderStatus,
    #[serde(alias = "cs")]
    pub conditional_status: Option<ConditionalStatus>,
    /// The sequencer transaction that terminated the orders. A termination at block start (an
    /// expiry, say) carries the block-start hash, which blocks with the same checkpoints share,
    /// so it does not identify one block.
    #[serde(alias = "stx")]
    pub sequencer_tx_hash: String,
}

/// Retirement of a position the exchange dropped before any trade opened it
/// (`PositionRemoved`), naming it by the same triple a [`Position`] event carries.
///
/// Drop the entry held for the triple: that position never opened and never returns. The
/// triple itself is freed, so a later `Positions` event can reuse it for a different position
/// of the same account and market — apply the frames of one triple in receive order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionRemoved {
    #[serde(alias = "ai")]
    pub account_id: String,
    #[serde(alias = "m")]
    pub market_id: String,
    #[serde(alias = "i")]
    pub index: i64,
}

/// Payload of a `ConnectionAborted` control frame.
///
/// Branch on `error_type`; `message` is human-readable and not stable.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConnectionAborted {
    pub error_type: WsAbortReason,
    pub message: String,
}

/// Funding-rate event (`FundingRate`): the rate of one market at one crank of its estimator,
/// with the estimator parameters that produced it.
///
/// One crank reaches every market of its funding source, so `id` repeats across the events it
/// produces. An estimator parameter is `None` while the indexer has seen no estimator for the
/// market's funding source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FundingRate {
    /// The IOTA transaction of the crank
    #[serde(alias = "sltx")]
    pub settlement_tx_hash: String,
    #[serde(alias = "i")]
    pub id: String,
    #[serde(alias = "m")]
    pub market_id: String,
    #[serde(alias = "fr")]
    pub funding_rate: Decimal,
    #[serde(alias = "pa")]
    pub premium_average: Decimal,
    #[serde(alias = "cp")]
    pub corrected_premium: Decimal,
    /// The index price that the crank used
    #[serde(alias = "ip")]
    pub index_price: Decimal,
    /// The estimate of a coming settlement, or the settlement itself
    #[serde(alias = "st")]
    pub status: FundingRateStatus,
    #[serde(alias = "imn")]
    pub impact_margin_notional: Decimal,
    #[serde(default, alias = "sf_ms")]
    pub settlement_frequency_ms: Option<u64>,
    #[serde(default, alias = "wlf")]
    pub window_length_factor: Option<u64>,
    #[serde(default, alias = "ir")]
    pub interest_rate: Option<Decimal>,
    #[serde(default, alias = "dl")]
    pub delta: Option<Decimal>,
    #[serde(default, alias = "ub")]
    pub upper_bound: Option<Decimal>,
    #[serde(default, alias = "ott_ms")]
    pub oracle_timestamp_tolerance_ms: Option<u64>,
    #[serde(alias = "ca_ms")]
    pub created_at_ms: u64,
}

/// Whether a [`FundingRate`] estimates a coming settlement or is the rate a settlement charged;
/// each carries only its own time. On the wire, an object with exactly one key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FundingRateStatus {
    Estimated(FundingEstimate),
    Settled(FundingSettlement),
}

/// The `Estimated` status of a [`FundingRate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FundingEstimate {
    /// Time of the settlement the rate estimates
    #[serde(alias = "nft_ms")]
    pub next_funding_time_ms: u64,
}

/// The `Settled` status of a [`FundingRate`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FundingSettlement {
    #[serde(alias = "sl_ms")]
    pub settled_at_ms: u64,
}

/// Market depth differential data from the stream
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MarketDepthDiff {
    #[serde(alias = "m")]
    pub market_id: String,
    #[serde(alias = "b")]
    pub buys: Vec<StreamPriceLevel>,
    #[serde(alias = "s")]
    pub sells: Vec<StreamPriceLevel>,
}

/// Price level from WebSocket stream (tuple format: [price, volume])
/// Volume is None when the level is removed
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamPriceLevel(pub Decimal, pub Option<Decimal>);

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    #[test]
    fn readers_implement_stream() {
        fn assert_stream<S: Stream>() {}
        assert_stream::<MultiplexStream>();
    }

    #[tokio::test]
    async fn next_or_idle_trips_on_stall() {
        let mut s = futures_util::stream::pending::<IndexerResult<u8>>();
        let err = next_or_idle(&mut s, Duration::from_millis(10))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::StreamIdle { .. }));
    }

    #[tokio::test]
    async fn next_or_idle_passes_ready_items_through() {
        let mut s = futures_util::stream::iter(vec![Ok::<u8, Error>(7)]);
        let got = next_or_idle(&mut s, Duration::from_millis(10))
            .await
            .unwrap();
        assert_eq!(got, Some(7));
    }

    #[test]
    fn registry_tracks_desired_subscriptions() {
        let reg = SubscriptionRegistry::default();
        reg.record(
            "btc".into(),
            vec![Topic::Orders(Scope::new().markets(["0xbtc"]))],
        );
        reg.record(
            "eth".into(),
            vec![Topic::Trades(Scope::new().markets(["0xeth"]))],
        );

        // re-recording a tag replaces its topics rather than duplicating
        reg.record(
            "btc".into(),
            vec![Topic::Orders(Scope::new().markets(["0xbtc2"]))],
        );
        reg.forget("eth");

        let snap = reg.snapshot();
        assert_eq!(snap.len(), 1);
        let (tag, topics) = &snap[0];
        assert_eq!(tag, "btc");
        assert_eq!(
            topics.as_slice(),
            [Topic::Orders(Scope::new().markets(["0xbtc2"]))]
        );
    }

    #[test]
    fn subscribe_frame_flattens_a_scoped_topic() {
        let topics = [Topic::Orders(
            Scope::new()
                .markets(["0xabc", "0xdef"])
                .accounts(["0x1", "0x2"]),
        )];
        let v: Value = json::from_str(&build_subscribe_frame("btc", topics).unwrap()).unwrap();
        assert_eq!(v["n"], "Subscribe");
        assert_eq!(v["d"]["tag"], "btc");
        assert_eq!(v["d"]["orders_market_ids"], json::json!(["0xabc", "0xdef"]));
        assert_eq!(v["d"]["orders_account_ids"], json::json!(["0x1", "0x2"]));
    }

    #[test]
    fn subscribe_frame_merges_topics_and_omits_empty_dimensions() {
        let topics = [
            Topic::Orders(Scope::new().markets(["0xabc"])),
            Topic::Orders(Scope::new().markets(["0xdef"])),
            Topic::Deposits(Accounts::new(["0x1"])),
        ];
        let v: Value = json::from_str(&build_subscribe_frame("btc", topics).unwrap()).unwrap();
        // two topics of one kind union their ids rather than the later replacing the earlier
        assert_eq!(v["d"]["orders_market_ids"], json::json!(["0xabc", "0xdef"]));
        assert_eq!(v["d"]["deposits_account_ids"], json::json!(["0x1"]));
        assert!(v["d"].get("orders_account_ids").is_none());
        assert!(v["d"].get("trades_market_ids").is_none());
    }

    #[test]
    fn heartbeat_is_the_only_connect_query_param() {
        assert_eq!(StreamParams::new().to_query_string(), "");
        assert_eq!(
            StreamParams::new().heartbeat(true).to_query_string(),
            "heartbeat=true"
        );
    }

    #[test]
    fn unsubscribe_frame_shape() {
        let v: Value = json::from_str(&build_unsubscribe_frame("btc").unwrap()).unwrap();
        assert_eq!(v["n"], "Unsubscribe");
        assert_eq!(v["d"]["tag"], "btc");
    }

    #[test]
    fn classifies_control_messages() {
        let ack = r#"{"v":1,"t_ms":1783382400000,"n":"SubscribeAck","d":{"tag":"btc"}}"#;
        assert_eq!(
            parse_stream_message(ack).unwrap(),
            StreamMessage::Control(ControlMessage::SubscribeAck {
                tag: "btc".to_string()
            })
        );

        let err = r#"{"v":1,"t_ms":1783382400000,"n":"ProtocolError","d":{"message":"bad"}}"#;
        assert_eq!(
            parse_stream_message(err).unwrap(),
            StreamMessage::Control(ControlMessage::ProtocolError {
                message: "bad".to_string()
            })
        );
    }

    #[test]
    fn heartbeat_carries_the_envelope_timestamp() {
        let beat = r#"{"v":1,"t_ms":1783382400000,"n":"Heartbeat","d":{}}"#;
        assert_eq!(
            parse_stream_message(beat).unwrap(),
            StreamMessage::Control(ControlMessage::Heartbeat {
                timestamp_ms: 1783382400000
            })
        );
    }

    #[test]
    fn heartbeat_without_a_timestamp_is_an_error() {
        // `t_ms` is required: a heartbeat that decoded to an epoch-zero timestamp would
        // drag back any clock the consumer advances from it
        let beat = r#"{"v":1,"n":"Heartbeat","d":{}}"#;
        assert!(parse_stream_message(beat).is_err());
    }

    #[test]
    fn classifies_data_event() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"12346","n":"MarketDepthDiff","d":{"m":"0xabc","b":[],"s":[]}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(event.state_version.as_deref(), Some("12346"));
        assert_eq!(event.timestamp_ms, 1783382401000);
        assert!(matches!(event.data, StreamEventData::MarketDepthDiff(_)));
    }

    #[test]
    fn subscribe_frame_names_the_funding_rate_markets() {
        let topics = [Topic::FundingRates(Markets::new(["0xbtc", "0xeth"]))];
        let v: Value = json::from_str(&build_subscribe_frame("funding", topics).unwrap()).unwrap();
        assert_eq!(
            v["d"]["funding_rates_market_ids"],
            json::json!(["0xbtc", "0xeth"])
        );
    }

    #[test]
    fn decodes_a_funding_rate_estimate() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"FundingRate","d":{"sltx":"0xtx","i":"0001","m":"0xbtc","fr":"0.0001","pa":"0.0002","cp":"0.0003","ip":"61250.5","st":{"Estimated":{"nft_ms":4102444800000}},"imn":"1000","sf_ms":3600000,"wlf":8,"ir":"0.00001","dl":null,"ub":"0.05","ott_ms":null,"ca_ms":1783382400500}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::FundingRate(rate) = event.data else {
            panic!("expected a funding rate, got {:?}", event.data);
        };
        assert_eq!(rate.settlement_tx_hash, "0xtx");
        assert_eq!(rate.id, "0001");
        assert_eq!(rate.market_id, "0xbtc");
        assert_eq!(rate.funding_rate.to_string(), "0.0001");
        assert_eq!(rate.premium_average.to_string(), "0.0002");
        assert_eq!(rate.corrected_premium.to_string(), "0.0003");
        assert_eq!(rate.index_price.to_string(), "61250.5");
        assert_eq!(
            rate.status,
            FundingRateStatus::Estimated(FundingEstimate {
                next_funding_time_ms: 4102444800000
            })
        );
        assert_eq!(rate.impact_margin_notional.to_string(), "1000");
        assert_eq!(rate.settlement_frequency_ms, Some(3600000));
        assert_eq!(rate.window_length_factor, Some(8));
        assert_eq!(
            rate.interest_rate.map(|r| r.to_string()).as_deref(),
            Some("0.00001")
        );
        assert_eq!(rate.delta, None);
        assert_eq!(
            rate.upper_bound.map(|r| r.to_string()).as_deref(),
            Some("0.05")
        );
        assert_eq!(rate.oracle_timestamp_tolerance_ms, None);
        assert_eq!(rate.created_at_ms, 1783382400500);
    }

    #[test]
    fn decodes_a_funding_rate_settlement() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"FundingRate","d":{"sltx":"0xtx","i":"0001","m":"0xbtc","fr":"0.0001","pa":"0.0002","cp":"0.0003","ip":"61250.5","st":{"Settled":{"sl_ms":1783382400000}},"imn":"1000","sf_ms":null,"wlf":null,"ir":null,"dl":null,"ub":null,"ott_ms":null,"ca_ms":1783382400500}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::FundingRate(rate) = event.data else {
            panic!("expected a funding rate, got {:?}", event.data);
        };
        assert_eq!(
            rate.status,
            FundingRateStatus::Settled(FundingSettlement {
                settled_at_ms: 1783382400000
            })
        );
    }

    #[test]
    fn decodes_an_account_event_of_an_unregistered_account() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Account","d":{"sv":"9","i":"0xacc","oid":"0xobj","ca_ms":1792003084156,"rga_ms":null,"ua_ms":1792003735927,"a":null,"ai":null,"as":"0x2::usdc::USDC","rp":"0","sb":[{"as":"0x2::usdc::USDC","b":"7"}],"cd":true,"cw":true,"ct":true,"idle":true,"irle":false,"iwse":true,"ois":false,"cwc":0,"cwt":"0","awcda":true,"acwda":false}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::Account(account) = event.data else {
            panic!("expected an account, got {:?}", event.data);
        };
        assert_eq!(account.account_index, None);
        assert_eq!(account.address, None);
        assert_eq!(account.registered_at_ms, None);
        assert!(account.is_deposit_limit_exempt);
        assert!(!account.is_rate_limit_exempt);
        assert!(account.is_withdrawal_safeguard_exempt);
        assert!(account.account_withdrawal_count_delay_active);
        assert!(!account.account_cumulative_withdrawal_delay_active);
        let [balance] = account.settled_balances.as_slice() else {
            panic!("expected one settled balance");
        };
        assert_eq!(balance.asset_id, "0x2::usdc::USDC");
        assert_eq!(balance.balance.to_string(), "7");
    }

    #[test]
    fn decodes_the_margin_totals_of_an_account_event_in_their_short_form() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Account","d":{"sv":"9","i":"0xacc","oid":"0xobj","ca_ms":1792003084156,"rga_ms":1792003084156,"ua_ms":1792003735927,"a":"0xowner","ai":"3","as":"0x2::usdc::USDC","rp":"0","e":"10250","ec":"10250","ei":"0","pmn":"30000","pmnc":"30000","pmni":"0","mm":"1025","mmu":"0.1","sb":[],"cd":true,"cw":true,"ct":true,"idle":false,"irle":false,"iwse":false,"ois":false,"cwc":0,"cwt":"0","awcda":false,"acwda":false,"fs":[]}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::Account(account) = event.data else {
            panic!("expected an account, got {:?}", event.data);
        };
        assert_eq!(account.equity_cross, Some(dec!(10250)));
        assert_eq!(account.equity_isolated, Some(dec!(0)));
        assert_eq!(account.position_mark_notional, Some(dec!(30000)));
        assert_eq!(account.position_mark_notional_cross, Some(dec!(30000)));
        assert_eq!(account.position_mark_notional_isolated, Some(dec!(0)));
        assert_eq!(account.maintenance_margin, Some(dec!(1025)));
        assert_eq!(account.maintenance_margin_usage, Some(dec!(0.1)));
    }

    #[test]
    fn subscribe_frame_names_the_account_events_accounts() {
        let topics = [Topic::AccountEvents(Accounts::new(["0x1", "0x2"]))];
        let v: Value = json::from_str(&build_subscribe_frame("feed", topics).unwrap()).unwrap();
        assert_eq!(
            v["d"]["account_events_account_ids"],
            json::json!(["0x1", "0x2"])
        );
    }

    #[test]
    fn decodes_a_liquidation_event_in_its_short_form() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Liquidation","d":{"i":13,"m":"0xbtc","a":"0xacc","mg":"Isolated","tr":"Requested","rb":"0xreq","mp":"61250.5","co":[],"cco":["77"],"pb":{"d":"Long","s":"2.5","r":7},"pa":{"d":null,"s":"0","r":8},"oc":"Takeover","od":{"rs":"Backstop","li":"0xliq","tid":834604724,"s":"2.5","p":"61200","b":"12.5"},"tids":[834604724],"ca_ms":1783382400500,"stx":"0xstx"}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::Liquidation(Liquidation {
                node_state_version: String::new(),
                liquidation_id: 13,
                market_id: "0xbtc".to_string(),
                account_id: "0xacc".to_string(),
                margin_group: Some(LiquidationMarginGroup::Isolated),
                trigger: LiquidationTrigger::Requested,
                requested_by: Some("0xreq".to_string()),
                mark_price: Some(dec!(61250.5)),
                cancelled_order_ids: Some(vec![]),
                cancelled_conditional_ids: Some(vec!["77".to_string()]),
                position_before: Some(LiquidatedPosition {
                    direction: Some(Direction::Long),
                    size: dec!(2.5),
                    revision: 7,
                }),
                position_after: Some(LiquidatedPosition {
                    direction: None,
                    size: dec!(0),
                    revision: 8,
                }),
                outcome: LiquidationOutcome::Takeover,
                outcome_detail: Some(LiquidationOutcomeDetail::Takeover(
                    LiquidationTakeoverClose {
                        reason: LiquidationTakeoverReason::Backstop,
                        liquidator_id: "0xliq".to_string(),
                        trade_id: 834604724,
                        size: dec!(2.5),
                        price: dec!(61200),
                        buffer: Some(dec!(12.5)),
                    }
                )),
                trade_ids: vec![834604724],
                created_at_ms: 1783382400500,
                sequencer_tx_hash: Some("0xstx".to_string()),
            })
        );
    }

    // an isolated position with no open contracts whose pool owes: the fund covers the debt and
    // nothing trades
    #[test]
    fn decodes_a_debt_cover_liquidation_in_its_short_form() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Liquidation","d":{"i":15,"m":"0xeth","a":"0xacc","mg":"Isolated","tr":"IsolatedDebt","rb":null,"mp":"64.12","co":["151","152"],"cco":[],"pb":{"d":null,"s":"0","r":12},"pa":{"d":null,"s":"0","r":12},"oc":"DebtCover","od":{"fu":"0xfund","sf":"0.069228"},"tids":[],"ca_ms":1783382400500,"stx":"0xstx"}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::Liquidation(Liquidation {
                node_state_version: String::new(),
                liquidation_id: 15,
                market_id: "0xeth".to_string(),
                account_id: "0xacc".to_string(),
                margin_group: Some(LiquidationMarginGroup::Isolated),
                trigger: LiquidationTrigger::IsolatedDebt,
                requested_by: None,
                mark_price: Some(dec!(64.12)),
                cancelled_order_ids: Some(vec!["151".to_string(), "152".to_string()]),
                cancelled_conditional_ids: Some(vec![]),
                position_before: Some(LiquidatedPosition {
                    direction: None,
                    size: dec!(0),
                    revision: 12,
                }),
                position_after: Some(LiquidatedPosition {
                    direction: None,
                    size: dec!(0),
                    revision: 12,
                }),
                outcome: LiquidationOutcome::DebtCover,
                outcome_detail: Some(LiquidationOutcomeDetail::DebtCover(LiquidationDebtCover {
                    fund: "0xfund".to_string(),
                    shortfall: dec!(0.069228),
                })),
                trade_ids: vec![],
                created_at_ms: 1783382400500,
                sequencer_tx_hash: Some("0xstx".to_string()),
            })
        );
    }

    #[test]
    fn decodes_a_position_frame_with_its_adl_close() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Position","d":{"ai":"0xcpty","m":"0xbtc","i":0,"r":19,"slr":19,"st":"Open","s":"2.5","tv":"4","tt":"242000","d":"Short","rp":"0","rpa":{"tp":"0","tf":"0","fp":"0"},"cv":"1.5","wl":"No","wa":"Partial","av":"1.5","at":"90750"}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::Position(position) = event.data else {
            panic!("expected a position, got {:?}", event.data);
        };
        assert_eq!(position.settlement_revision, 19);
        assert_eq!(position.was_liquidated, Some(WasLiquidated::No));
        assert_eq!(position.was_closed_by_adl, Some(WasClosedByAdl::Partial));
        assert_eq!(position.adl_volume, Some(dec!(1.5)));
        assert_eq!(position.adl_turnover, Some(dec!(90750)));
    }

    #[test]
    fn decodes_the_exposure_notional_of_a_position_frame() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"Position","d":{"ai":"0xacc","m":"0xbtc","i":0,"r":19,"slr":19,"st":"Open","s":"0.5","tv":"0.5","tt":"40000","d":"Long","rp":"0","rpa":{"tp":"0","tf":"0","fp":"0"},"cv":"0","pv":{"fr":true,"ra_ms":1792003735927,"mp":"80000","hsp":false,"nv":"40000","mnv":"100000","mac":"3000","mao":"500","en":"80150","up":"0","lp":"44000"}}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        let StreamEventData::Position(position) = event.data else {
            panic!("expected a position, got {:?}", event.data);
        };
        let Some(live_values) = position.live_values else {
            panic!("expected live values");
        };
        assert_eq!(live_values.exposure_notional, Some(dec!(80150)));
    }

    #[test]
    fn decodes_account_events_in_their_short_form() {
        let rejected = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"AccountEvent","d":{"t":"WithdrawalRejected","v":1,"d":{"ai":"0xacc","n":5,"ar":"200","s":"Completed","cs":"Failure","ca_ms":1783382400500,"ctx":"0xctx"}}}"#;
        let StreamMessage::Event(event) = parse_stream_message(rejected).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::AccountEvent(AccountEventEnvelope {
                event_type: AccountEventType::WithdrawalRejected,
                version: 1,
                data: AccountEvent::WithdrawalRejected(WithdrawalRejected {
                    account_id: "0xacc".to_string(),
                    nonce: 5,
                    amount_requested: dec!(200),
                    status: WithdrawalStatus::Completed,
                    completion_status: Some(WithdrawalCompletionStatus::Failure),
                    completed_at_ms: 1783382400500,
                    completion_tx_hash: "0xctx".to_string(),
                }),
            })
        );

        // the stream's deposit frame carries no `sv`, and its `a` is the amount
        let deposit = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"AccountEvent","d":{"t":"DepositCompleted","v":1,"d":{"sltx":"0xdep","i":"0001","ai":"0xacc","a":"1000.5","da_ms":1783382400500}}}"#;
        let StreamMessage::Event(event) = parse_stream_message(deposit).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::AccountEvent(AccountEventEnvelope {
                event_type: AccountEventType::DepositCompleted,
                version: 1,
                data: AccountEvent::DepositCompleted(Deposit {
                    node_state_version: String::new(),
                    id: "0001".to_string(),
                    account_id: "0xacc".to_string(),
                    amount: dec!(1000.5),
                    settlement_tx_hash: "0xdep".to_string(),
                    deposited_at_ms: 1783382400500,
                }),
            })
        );

        // the book closed part of an isolated position and the liquidator took over the rest
        let partial = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"AccountEvent","d":{"t":"PartialLiquidationCompleted","v":1,"d":{"i":14,"m":"0xbtc","a":"0xacc","pb":{"d":"Long","s":"0.5","r":41},"pa":{"d":null,"s":"0","r":42},"od":{"oid":"834604710","lp":"60900","rq":"0.5","f":"0.4","tids":[834604724],"tk":{"rs":"Backstop","li":"0xliq","tid":834604725,"s":"0.1","p":"60800","b":"2.5"}},"ca_ms":1783382400500,"stx":"0xstx"}}}"#;
        let StreamMessage::Event(event) = parse_stream_message(partial).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::AccountEvent(AccountEventEnvelope {
                event_type: AccountEventType::PartialLiquidationCompleted,
                version: 1,
                data: AccountEvent::PartialLiquidationCompleted(PartialLiquidationCompleted {
                    liquidation_id: 14,
                    market_id: "0xbtc".to_string(),
                    account_id: "0xacc".to_string(),
                    position_before: Some(LiquidatedPosition {
                        direction: Some(Direction::Long),
                        size: dec!(0.5),
                        revision: 41,
                    }),
                    position_after: Some(LiquidatedPosition {
                        direction: None,
                        size: dec!(0),
                        revision: 42,
                    }),
                    outcome_detail: LiquidationOnBookClose {
                        order_id: "834604710".to_string(),
                        limit_price: dec!(60900),
                        requested: dec!(0.5),
                        filled: dec!(0.4),
                        trade_ids: vec![834604724],
                        takeover: Some(LiquidationTakeoverClose {
                            reason: LiquidationTakeoverReason::Backstop,
                            liquidator_id: "0xliq".to_string(),
                            trade_id: 834604725,
                            size: dec!(0.1),
                            price: dec!(60800),
                            buffer: Some(dec!(2.5)),
                        }),
                    },
                    created_at_ms: 1783382400500,
                    sequencer_tx_hash: Some("0xstx".to_string()),
                }),
            })
        );

        // ADL closed the counterparty's whole position; the round states no debt, and its
        // liquidation has no sequencer transaction
        let adl = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"AccountEvent","d":{"t":"PositionAutoDeleveraged","v":1,"d":{"i":15,"m":"0xbtc","a":"0xcpty","tid":834604726,"s":"1.5","p":"60500","mp":null,"ds":null,"pb":{"d":"Short","s":"1.5","r":18},"pa":{"d":null,"s":"0","r":19},"ca_ms":1783382400500,"stx":null}}}"#;
        let StreamMessage::Event(event) = parse_stream_message(adl).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::AccountEvent(AccountEventEnvelope {
                event_type: AccountEventType::PositionAutoDeleveraged,
                version: 1,
                data: AccountEvent::PositionAutoDeleveraged(PositionAutoDeleveraged {
                    liquidation_id: 15,
                    market_id: "0xbtc".to_string(),
                    account_id: "0xcpty".to_string(),
                    trade_id: 834604726,
                    size: dec!(1.5),
                    price: dec!(60500),
                    mark_price: None,
                    debt_share: None,
                    position_before: Some(LiquidatedPosition {
                        direction: Some(Direction::Short),
                        size: dec!(1.5),
                        revision: 18,
                    }),
                    position_after: Some(LiquidatedPosition {
                        direction: None,
                        size: dec!(0),
                        revision: 19,
                    }),
                    created_at_ms: 1783382400500,
                    sequencer_tx_hash: None,
                }),
            })
        );
    }

    #[test]
    fn decodes_an_order_update_with_its_fill_state_and_receipt() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"9","n":"OrderUpdated","d":{"i":"834604701","ci":null,"a":"0xacc","m":"0xbtc","fq":"0.4","rq":"0.1","sq":"0","afp":"61000","ov":"30500","fov":"24400","ua_ms":1783382400500,"st":"Active","er":null,"stx":"0xstx"}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::OrderUpdate(OrderUpdate {
                id: "834604701".to_string(),
                client_order_id: None,
                account_id: "0xacc".to_string(),
                market_id: "0xbtc".to_string(),
                filled_quantity: dec!(0.4),
                remaining_quantity: dec!(0.1),
                stopped_quantity: dec!(0),
                average_filled_price: dec!(61000),
                order_value: Some(dec!(30500)),
                filled_order_value: dec!(24400),
                updated_at_ms: 1783382400500,
                status: OrderStatus::Active,
                error: None,
                sequencer_tx_hash: "0xstx".to_string(),
            })
        );
    }

    #[test]
    fn decodes_position_removed_triple() {
        let text = r#"{"v":1,"t_ms":1783382401000,"sv":"7","n":"PositionRemoved","d":{"ai":"0xacc","m":"0xbtc","i":3}}"#;
        let StreamMessage::Event(event) = parse_stream_message(text).unwrap() else {
            panic!("expected a data event");
        };
        assert_eq!(
            event.data,
            StreamEventData::PositionRemoved(PositionRemoved {
                account_id: "0xacc".to_string(),
                market_id: "0xbtc".to_string(),
                index: 3,
            })
        );
    }
}
