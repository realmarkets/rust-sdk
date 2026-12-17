use std::time::Duration;

use tokio_tungstenite::connect_async;

use crate::{
    error::{Error, IndexerResult},
    params::*,
    stream::*,
    types::*,
};

/// Deadline for a single request, body download included. The paginated `list_all_*` helpers
/// spend this per page, so a caller needing a wall-clock bound on the whole call must add its own.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Deadline for TCP + TLS establishment, and for the websocket handshake.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// Keepalive probe interval on pooled sockets, so a connection silently black-holed by the
/// network is discarded rather than handed to the next request.
pub const DEFAULT_TCP_KEEPALIVE: Duration = Duration::from_secs(30);

/// Client for interacting with the external indexer API
#[derive(Clone)]
pub struct Client {
    base_url: String,
    ws_url: String,
    client: reqwest::Client,
    connect_timeout: Duration,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("base_url", &self.base_url)
            .field("ws_url", &self.ws_url)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

/// Decode a response body against its HTTP status. Success bodies are parsed
/// directly as `T` (so a schema drift surfaces as a serde error naming the
/// exact field, rather than being masked by an untagged fallback); non-success
/// bodies are parsed as an `{error}` envelope; any non-success body that is not one — an
/// empty 500, a proxy's HTML 502 — maps to [`Error::Status`] instead.
fn parse_api_response<T: serde::de::DeserializeOwned>(
    status: reqwest::StatusCode,
    bytes: &[u8],
) -> IndexerResult<T> {
    if status.is_success() {
        return json::from_slice::<T>(bytes).map_err(Error::from);
    }

    match json::from_slice::<ErrorEnvelope>(bytes) {
        Ok(ErrorEnvelope { error }) => return Err(Error::Api(error)),
        Err(_) => {
            return Err(Error::Status {
                status,
                body: String::from_utf8_lossy(bytes).into_owned(),
            });
        }
    }
}

/// Builds a [`Client`], for callers that need bounds other than the defaults.
///
/// Endpoints come either from an environment selector or from [`base_url`] + [`ws_url`]; a later
/// call overrides an earlier one, so an environment can be picked and then partly redirected.
///
/// ```no_run
/// # use std::time::Duration;
/// # fn main() -> indexer_api::IndexerResult<()> {
/// let client = indexer_api::Client::builder()
///     .testnet()
///     .request_timeout(Duration::from_secs(5))
///     .build()?;
/// # Ok(())
/// # }
/// ```
///
/// [`base_url`]: ClientBuilder::base_url
/// [`ws_url`]: ClientBuilder::ws_url
pub struct ClientBuilder {
    base_url: Option<String>,
    ws_url: Option<String>,
    request_timeout: Duration,
    connect_timeout: Duration,
    tcp_keepalive: Duration,
}

impl Default for ClientBuilder {
    fn default() -> ClientBuilder {
        return ClientBuilder {
            base_url: None,
            ws_url: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            tcp_keepalive: DEFAULT_TCP_KEEPALIVE,
        };
    }
}

impl ClientBuilder {
    /// Set the HTTP base URL.
    pub fn base_url(mut self, base_url: impl Into<String>) -> ClientBuilder {
        self.base_url = Some(base_url.into());
        return self;
    }

    /// Set the WebSocket base URL.
    pub fn ws_url(mut self, ws_url: impl Into<String>) -> ClientBuilder {
        self.ws_url = Some(ws_url.into());
        return self;
    }

    /// Point at the testnet endpoints.
    pub fn testnet(self) -> ClientBuilder {
        return self.network(networks::Network::Testnet);
    }

    /// Point at the mainnet endpoints.
    pub fn mainnet(self) -> ClientBuilder {
        return self.network(networks::Network::Mainnet);
    }

    fn network(self, network: networks::Network) -> ClientBuilder {
        return self.endpoints(network.indexer_url(), network.indexer_ws_url());
    }

    /// Deadline for a single request, body download included. Paginated helpers spend it per page.
    pub fn request_timeout(mut self, timeout: Duration) -> ClientBuilder {
        self.request_timeout = timeout;
        return self;
    }

    /// Deadline for TCP + TLS establishment, and for the websocket handshake.
    pub fn connect_timeout(mut self, timeout: Duration) -> ClientBuilder {
        self.connect_timeout = timeout;
        return self;
    }

    /// Keepalive probe interval on pooled sockets.
    pub fn tcp_keepalive(mut self, interval: Duration) -> ClientBuilder {
        self.tcp_keepalive = interval;
        return self;
    }

    pub fn build(self) -> IndexerResult<Client> {
        let base_url = self.base_url.ok_or(Error::MissingEndpoint("base_url"))?;
        let ws_url = self.ws_url.ok_or(Error::MissingEndpoint("ws_url"))?;

        let client = reqwest::Client::builder()
            .timeout(self.request_timeout)
            .connect_timeout(self.connect_timeout)
            .tcp_keepalive(self.tcp_keepalive)
            .build()?;

        return Ok(Client {
            base_url,
            ws_url,
            client,
            connect_timeout: self.connect_timeout,
        });
    }

    fn endpoints(mut self, base_url: &str, ws_url: &str) -> ClientBuilder {
        self.base_url = Some(base_url.to_string());
        self.ws_url = Some(ws_url.to_string());
        return self;
    }
}

impl Client {
    /// Start building a client with the default timeouts.
    pub fn builder() -> ClientBuilder {
        return ClientBuilder::default();
    }

    /// Create a new Client with the given base URL and WebSocket URL
    pub fn new(base_url: impl Into<String>, ws_url: impl Into<String>) -> IndexerResult<Self> {
        return Client::builder().base_url(base_url).ws_url(ws_url).build();
    }

    /// Create a new Client for the testnet environment
    pub fn new_testnet() -> IndexerResult<Self> {
        return Client::builder().testnet().build();
    }

    /// Create a new Client for the mainnet environment
    pub fn new_mainnet() -> IndexerResult<Self> {
        return Client::builder().mainnet().build();
    }

    /// Get the base URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Get the WebSocket URL
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Body of the root endpoint. Unlike every other method here it does not inspect the HTTP
    /// status, so a non-success response still returns `Ok` carrying the error body — use
    /// [`Client::health_check`] when you need a liveness check that fails on a bad status.
    pub async fn root(&self) -> IndexerResult<String> {
        let url = format!("{}/", self.base_url);
        let response = self.client.get(&url).send().await?;
        let text = response.text().await?;
        Ok(text)
    }

    /// Health check endpoint - returns information about the API health and state of the indexing
    pub async fn health_check(&self) -> IndexerResult<HealthInfo> {
        let url = format!("{}/health", self.base_url);
        let response = self.client.get(&url).send().await?;

        let wrapper: HealthResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List all fills for an account with optional filters and pagination
    pub async fn list_fills(
        &self,
        account_id: &str,
        params: ListFillsParams,
    ) -> IndexerResult<ListFillsResponse> {
        let mut url = format!("{}/api/v1/accounts/{}/fills", self.base_url, account_id);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all fills for an account by automatically paginating through all pages
    pub async fn list_all_fills(
        &self,
        account_id: &str,
        filters: Option<ListFillsFilters>,
    ) -> IndexerResult<Vec<Fill>> {
        paginate!(self, ListFillsParams, filters, list_fills, account_id)
    }

    /// List all margin modes for an account with optional filters and pagination
    pub async fn list_margin_modes(
        &self,
        account_id: &str,
        params: ListMarginModesParams,
    ) -> IndexerResult<ListMarginModesResponse> {
        let mut url = format!(
            "{}/api/v1/accounts/{}/margin-mode",
            self.base_url, account_id
        );

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all margin modes for an account by automatically paginating through all pages
    pub async fn list_all_margin_modes(
        &self,
        account_id: &str,
        filters: Option<ListMarginModesFilters>,
    ) -> IndexerResult<Vec<MarginMode>> {
        paginate!(
            self,
            ListMarginModesParams,
            filters,
            list_margin_modes,
            account_id
        )
    }

    /// List all assets with optional filters and pagination
    pub async fn list_assets(&self, params: ListAssetsParams) -> IndexerResult<ListAssetsResponse> {
        let mut url = format!("{}/api/v1/assets", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all assets by automatically paginating through all pages
    pub async fn list_all_assets(
        &self,
        filters: Option<ListAssetsFilters>,
    ) -> IndexerResult<Vec<Asset>> {
        paginate!(self, ListAssetsParams, filters, list_assets)
    }

    /// List all balance updates with optional filters and pagination
    pub async fn list_balance_updates(
        &self,
        params: ListBalanceUpdatesParams,
    ) -> IndexerResult<ListBalanceUpdatesResponse> {
        let mut url = format!("{}/api/v1/balance-updates", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all balance updates by automatically paginating through all pages
    pub async fn list_all_balance_updates(
        &self,
        filters: Option<ListBalanceUpdatesFilters>,
    ) -> IndexerResult<Vec<BalanceUpdate>> {
        paginate!(
            self,
            ListBalanceUpdatesParams,
            filters,
            list_balance_updates
        )
    }

    /// Get the latest contracts
    pub async fn list_latest_contracts(&self) -> IndexerResult<ContractsResponse> {
        let url = format!("{}/api/v1/contracts/latest", self.base_url);
        let response = self.client.get(&url).send().await?;

        let wrapper: ContractsResponseWrapper = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List the DEX package publish and upgrade history with pagination.
    ///
    /// Grouped by lineage (`original_id` ascending, latest version first).
    pub async fn list_contracts_package_history(
        &self,
        params: ListContractsPackageHistoryParams,
    ) -> IndexerResult<ListContractsPackageHistoryResponse> {
        let mut url = format!("{}/api/v1/contracts/package-history", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List the entire DEX package history by automatically paginating through all pages
    pub async fn list_all_contracts_package_history(
        &self,
        filters: Option<NoFilters>,
    ) -> IndexerResult<Vec<Package>> {
        paginate!(
            self,
            ListContractsPackageHistoryParams,
            filters,
            list_contracts_package_history
        )
    }

    /// List orders for a specific account with optional filters and pagination
    pub async fn list_account_orders(
        &self,
        account_id: &str,
        params: ListOrdersParams,
    ) -> IndexerResult<ListOrdersResponse> {
        let mut url = format!("{}/api/v1/accounts/{}/orders", self.base_url, account_id);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all orders for an account by automatically paginating through all pages
    pub async fn list_all_account_orders(
        &self,
        account_id: &str,
        filters: Option<ListOrdersFilters>,
    ) -> IndexerResult<Vec<Order>> {
        paginate!(
            self,
            ListOrdersParams,
            filters,
            list_account_orders,
            account_id
        )
    }

    /// List all trades with optional filters and pagination
    pub async fn list_trades(&self, params: ListTradesParams) -> IndexerResult<ListTradesResponse> {
        let mut url = format!("{}/api/v1/trades", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all trades by automatically paginating through all pages
    pub async fn list_all_trades(
        &self,
        filters: Option<ListTradesFilters>,
    ) -> IndexerResult<Vec<Trade>> {
        paginate!(self, ListTradesParams, filters, list_trades)
    }

    /// List liquidations with optional filters and pagination
    pub async fn list_liquidations(
        &self,
        params: ListLiquidationsParams,
    ) -> IndexerResult<ListLiquidationsResponse> {
        let mut url = format!("{}/api/v1/liquidations", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all liquidations by automatically paginating through all pages
    pub async fn list_all_liquidations(
        &self,
        filters: Option<ListLiquidationsFilters>,
    ) -> IndexerResult<Vec<Liquidation>> {
        paginate!(self, ListLiquidationsParams, filters, list_liquidations)
    }

    /// Connect to the WebSocket stream.
    ///
    /// Returns a cloneable [`StreamHandle`] for adding/removing dynamic subscriptions and a
    /// [`MultiplexStream`] for reading events and control messages. The connection opens with
    /// no subscription — `params` carries only connect-time settings (`heartbeat`) — so add
    /// topics with [`StreamHandle::subscribe`] once connected.
    pub async fn connect_multiplex_stream(
        &self,
        params: StreamParams,
    ) -> IndexerResult<(StreamHandle, MultiplexStream)> {
        let mut url = format!("{}/api/v1/streams/events", self.ws_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let ws_stream = self.handshake(&url).await?;

        return Ok(MultiplexStream::from_socket(ws_stream));
    }

    /// Open a fresh multiplex connection and replay `previous`'s active subscriptions onto it.
    ///
    /// Use this after a [`MultiplexStream`] ends (`None`) or errors: pass the same connect-time
    /// `params` you connected with and the old [`StreamHandle`], whose tracked subscriptions are
    /// re-sent on the new connection. Returns a new `(StreamHandle, MultiplexStream)` pair; the
    /// old ones can be dropped.
    ///
    /// [`StreamHandle`]: crate::StreamHandle
    pub async fn reconnect_multiplex_stream(
        &self,
        params: StreamParams,
        previous: &StreamHandle,
    ) -> IndexerResult<(StreamHandle, MultiplexStream)> {
        let (handle, stream) = self.connect_multiplex_stream(params).await?;
        for (tag, filters) in previous.subscriptions() {
            handle.subscribe(tag, filters).await?;
        }
        return Ok((handle, stream));
    }

    /// Helper to handle API responses that might contain errors
    async fn handle_response<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
    ) -> IndexerResult<T> {
        let status = response.status();
        let bytes = response.bytes().await?;
        return parse_api_response(status, &bytes);
    }

    /// Open a websocket under the connect deadline. `connect_async` carries no timeout of its own,
    /// so a black-holed path would otherwise leave the caller waiting indefinitely.
    async fn handshake(&self, url: &str) -> IndexerResult<WsStream> {
        return match tokio::time::timeout(self.connect_timeout, connect_async(url)).await {
            Ok(result) => Ok(result?.0),
            Err(_) => Err(Error::ConnectTimeout {
                timeout: self.connect_timeout,
            }),
        };
    }

    /// Get market depth (order book) for a given market ID
    pub async fn market_depth(&self, market_id: &str) -> IndexerResult<MarketDepth> {
        let url = format!("{}/api/v1/markets/{}/depth", self.base_url, market_id);
        let response = self.client.get(&url).send().await?;

        // For market_depth, the success response has a "data" wrapper
        let wrapper: MarketDepthResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// Get the full live order book (every open order) for a given market ID.
    ///
    /// Returns every currently open order (status `Active`, `Delayed`, or `Pending`), sorted by
    /// creation time ascending. Unlike the order-listing endpoints, this includes open orders of
    /// high-frequency accounts, so it is the endpoint to bootstrap or rebuild a market's order
    /// book. Not paginated; a market with no open orders returns an empty list.
    pub async fn market_orderbook(&self, market_id: &str) -> IndexerResult<Vec<Order>> {
        let url = format!("{}/api/v1/markets/{}/orderbook", self.base_url, market_id);
        let response = self.client.get(&url).send().await?;

        let wrapper: MarketOrderbookResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// Get market insurance summary for a given market ID
    pub async fn market_insurance(&self, market_id: &str) -> IndexerResult<MarketInsuranceSummary> {
        let url = format!("{}/api/v1/markets/{}/insurance", self.base_url, market_id);
        let response = self.client.get(&url).send().await?;

        let wrapper: MarketInsuranceSummaryResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// Get platform-level exchange state
    pub async fn get_exchange(&self) -> IndexerResult<Exchange> {
        let url = format!("{}/api/v1/exchange", self.base_url);
        let response = self.client.get(&url).send().await?;

        let wrapper: ExchangeResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List active cooldown entries for a market's insurance queue with optional filters and pagination
    pub async fn list_market_insurance_cooldowns(
        &self,
        market_id: &str,
        params: ListMarketInsuranceCooldownsParams,
    ) -> IndexerResult<ListMarketInsuranceCooldownsResponse> {
        let mut url = format!(
            "{}/api/v1/markets/{}/insurance-cooldown",
            self.base_url, market_id
        );

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all market insurance cooldowns by automatically paginating through all pages
    pub async fn list_all_market_insurance_cooldowns(
        &self,
        market_id: &str,
        filters: Option<ListMarketInsuranceCooldownsFilters>,
    ) -> IndexerResult<Vec<InsuranceCooldown>> {
        paginate!(
            self,
            ListMarketInsuranceCooldownsParams,
            filters,
            list_market_insurance_cooldowns,
            market_id
        )
    }

    /// Get market ticker (statistics) for a given market ID
    pub async fn market_ticker(&self, market_id: &str) -> IndexerResult<MarketTicker> {
        let url = format!("{}/api/v1/markets/{}/ticker", self.base_url, market_id);
        let response = self.client.get(&url).send().await?;

        // For market_ticker, the success response has a "data" wrapper
        let wrapper: MarketTickerResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List all accounts with optional filters and pagination
    pub async fn list_accounts(
        &self,
        params: ListAccountsParams,
    ) -> IndexerResult<ListAccountsResponse> {
        let mut url = format!("{}/api/v1/accounts", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all accounts by automatically paginating through all pages
    pub async fn list_all_accounts(
        &self,
        filters: Option<ListAccountsFilters>,
    ) -> IndexerResult<Vec<Account>> {
        paginate!(self, ListAccountsParams, filters, list_accounts)
    }

    /// Get a single account by its ID
    pub async fn get_account(&self, account_id: &str) -> IndexerResult<Account> {
        let url = format!("{}/api/v1/accounts/{}", self.base_url, account_id);
        let response = self.client.get(&url).send().await?;

        let wrapper: AccountResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List the events of one account (deposits, withdrawal requests and terminal steps,
    /// finished liquidations of each market of a round), newest first by default.
    ///
    /// The feed is ordered by the instant of each event and holds only the events the indexer
    /// applied after the feed was deployed: there is no history before that point. A
    /// liquidation entry ends the round on its market; it does not say the account is safe.
    pub async fn list_account_events(
        &self,
        account_id: &str,
        params: ListAccountEventsParams,
    ) -> IndexerResult<ListAccountEventsResponse> {
        let mut url = format!("{}/api/v1/accounts/{}/events", self.base_url, account_id);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all events of one account by automatically paginating through all pages
    pub async fn list_all_account_events(
        &self,
        account_id: &str,
    ) -> IndexerResult<Vec<AccountEventEnvelope>> {
        let filters: Option<NoFilters> = None;
        paginate!(
            self,
            ListAccountEventsParams,
            filters,
            list_account_events,
            account_id
        )
    }

    /// List open and pending positions with optional filters and pagination
    pub async fn list_positions_live(
        &self,
        params: ListPositionsLiveParams,
    ) -> IndexerResult<ListPositionsResponse> {
        let mut url = format!("{}/api/v1/positions/live", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all open and pending positions by automatically paginating through all pages
    pub async fn list_all_positions_live(
        &self,
        filters: Option<ListPositionsLiveFilters>,
    ) -> IndexerResult<Vec<Position>> {
        paginate!(self, ListPositionsLiveParams, filters, list_positions_live)
    }

    /// List closed positions with optional filters and pagination
    pub async fn list_positions_historic(
        &self,
        params: ListPositionsHistoricParams,
    ) -> IndexerResult<ListPositionsResponse> {
        let mut url = format!("{}/api/v1/positions/historic", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all closed positions by automatically paginating through all pages
    pub async fn list_all_positions_historic(
        &self,
        filters: Option<ListPositionsHistoricFilters>,
    ) -> IndexerResult<Vec<Position>> {
        paginate!(
            self,
            ListPositionsHistoricParams,
            filters,
            list_positions_historic
        )
    }

    /// List all markets with optional filters and pagination
    pub async fn list_markets(
        &self,
        params: ListMarketsParams,
    ) -> IndexerResult<ListMarketsResponse> {
        let mut url = format!("{}/api/v1/markets", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all markets by automatically paginating through all pages
    pub async fn list_all_markets(
        &self,
        filters: Option<ListMarketsFilters>,
    ) -> IndexerResult<Vec<Market>> {
        paginate!(self, ListMarketsParams, filters, list_markets)
    }

    /// List rolling 24h market statistics with optional pagination
    pub async fn list_market_tickers(
        &self,
        params: ListMarketTickersParams,
    ) -> IndexerResult<ListMarketTickersResponse> {
        let mut url = format!("{}/api/v1/markets/tickers", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all market tickers by automatically paginating through all pages
    pub async fn list_all_market_tickers(&self) -> IndexerResult<Vec<MarketTicker>> {
        let filters: Option<NoFilters> = None;
        paginate!(self, ListMarketTickersParams, filters, list_market_tickers)
    }

    /// List deposits with optional filters and pagination
    pub async fn list_deposits(
        &self,
        params: ListDepositsParams,
    ) -> IndexerResult<ListDepositsResponse> {
        let mut url = format!("{}/api/v1/deposits", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all deposits by automatically paginating through all pages
    pub async fn list_all_deposits(
        &self,
        filters: Option<ListDepositsFilters>,
    ) -> IndexerResult<Vec<Deposit>> {
        paginate!(self, ListDepositsParams, filters, list_deposits)
    }

    /// List withdrawals with optional filters and pagination
    pub async fn list_withdrawals(
        &self,
        params: ListWithdrawalsParams,
    ) -> IndexerResult<ListWithdrawalsResponse> {
        let mut url = format!("{}/api/v1/withdrawals", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all withdrawals by automatically paginating through all pages
    pub async fn list_all_withdrawals(
        &self,
        filters: Option<ListWithdrawalsFilters>,
    ) -> IndexerResult<Vec<Withdrawal>> {
        paginate!(self, ListWithdrawalsParams, filters, list_withdrawals)
    }

    /// List insurance sources with optional filters and pagination
    pub async fn list_insurance_sources(
        &self,
        params: ListInsuranceSourcesParams,
    ) -> IndexerResult<ListInsuranceSourcesResponse> {
        let mut url = format!("{}/api/v1/insurance-sources", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all insurance sources by automatically paginating through all pages
    pub async fn list_all_insurance_sources(
        &self,
        filters: Option<ListInsuranceSourcesFilters>,
    ) -> IndexerResult<Vec<InsuranceSource>> {
        paginate!(
            self,
            ListInsuranceSourcesParams,
            filters,
            list_insurance_sources
        )
    }

    /// Get a single insurance source by its ID
    pub async fn get_insurance_source(&self, source_id: &str) -> IndexerResult<InsuranceSource> {
        let url = format!("{}/api/v1/insurance-sources/{}", self.base_url, source_id);
        let response = self.client.get(&url).send().await?;

        let wrapper: InsuranceSourceResponse = self.handle_response(response).await?;
        Ok(wrapper.data)
    }

    /// List insurance source cooldowns with optional filters and pagination
    pub async fn list_insurance_source_cooldowns(
        &self,
        source_id: &str,
        params: ListInsuranceSourceCooldownsParams,
    ) -> IndexerResult<ListInsuranceSourceCooldownsResponse> {
        let mut url = format!(
            "{}/api/v1/insurance-sources/{}/cooldown",
            self.base_url, source_id
        );

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all insurance source cooldowns by automatically paginating through all pages
    pub async fn list_all_insurance_source_cooldowns(
        &self,
        source_id: &str,
        filters: Option<ListInsuranceSourceCooldownsFilters>,
    ) -> IndexerResult<Vec<InsuranceCooldown>> {
        paginate!(
            self,
            ListInsuranceSourceCooldownsParams,
            filters,
            list_insurance_source_cooldowns,
            source_id
        )
    }

    /// List funding payments with optional filters and pagination
    pub async fn list_funding_payments(
        &self,
        params: ListFundingPaymentsParams,
    ) -> IndexerResult<ListFundingPaymentsResponse> {
        let mut url = format!("{}/api/v1/funding-payments", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List all funding payments by automatically paginating through all pages
    pub async fn list_all_funding_payments(
        &self,
        filters: Option<ListFundingPaymentsFilters>,
    ) -> IndexerResult<Vec<FundingPayment>> {
        paginate!(
            self,
            ListFundingPaymentsParams,
            filters,
            list_funding_payments
        )
    }

    /// List the funding rate history, one row per market per settlement, with optional
    /// filters and pagination
    pub async fn list_funding_rates_historic(
        &self,
        params: ListFundingRatesHistoricParams,
    ) -> IndexerResult<ListFundingRatesHistoricResponse> {
        let mut url = format!("{}/api/v1/funding-rates/historic", self.base_url);

        let query_string = params.to_query_string();
        if !query_string.is_empty() {
            url.push('?');
            url.push_str(&query_string);
        }

        let response = self.client.get(&url).send().await?;
        return self.handle_response(response).await;
    }

    /// List the whole funding rate history by automatically paginating through all pages
    pub async fn list_all_funding_rates_historic(
        &self,
        filters: Option<ListFundingRatesHistoricFilters>,
    ) -> IndexerResult<Vec<SettledFundingRate>> {
        paginate!(
            self,
            ListFundingRatesHistoricParams,
            filters,
            list_funding_rates_historic
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
        thread,
        time::Instant,
    };

    use reqwest::StatusCode;
    use rust_decimal_macros::dec;

    use super::{Client, Duration, parse_api_response};
    use crate::{
        error::Error,
        params::{ListFillsFilters, ListLiquidationsFilters},
        types::{
            AccountEvent, AccountEventType, AccountFeeRate, AccountFees, Code, Direction,
            LiquidatedPosition, Liquidation, LiquidationAdlClose, LiquidationAdlFill,
            LiquidationDebtCover, LiquidationInsuranceClose, LiquidationMarginGroup,
            LiquidationOnBookClose, LiquidationOutcome, LiquidationOutcomeDetail,
            LiquidationTakeoverClose, LiquidationTakeoverReason, LiquidationTrigger, LiquidityStep,
            ListAccountEventsResponse, ListAccountsResponse, ListLiquidationsResponse,
            ListMarketsResponse, MarketTradingMode, MarketTradingSession, MarketTradingSessionRule,
            MarketTradingSessionSettings, OrderLiquidationCompleted, PartialLiquidationCompleted,
            PositionAutoDeleveraged, WithdrawalRejected, WithdrawalStatus,
        },
    };

    /// Accept connections and never answer, holding them open so a client waits on a response
    /// that never arrives rather than seeing the socket close. Returns the bound base url.
    fn silent_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("read listener addr");

        thread::spawn(move || {
            let mut held: Vec<TcpStream> = vec![];
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => held.push(stream),
                    Err(_) => break,
                }
            }
        });

        return format!("http://{addr}");
    }

    /// Answer a single request with `body` as a 200 and report that request's target (path and
    /// query) on the returned channel. Returns the bound base url.
    fn one_shot_server(body: &'static str) -> (String, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("read listener addr");
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept the client");
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            reader.read_line(&mut line).expect("read the request line");
            let target = line
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            // drain the headers: closing with unread input resets the connection
            while line != "\r\n" {
                line.clear();
                reader.read_line(&mut line).expect("read a header line");
            }
            tx.send(target).expect("report the request target");

            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            (&stream)
                .write_all(response.as_bytes())
                .expect("write the response");
        });

        return (format!("http://{addr}"), rx);
    }

    #[tokio::test]
    async fn paginated_listing_requests_the_servers_maximum_page() {
        let (base_url, request_target) =
            one_shot_server(r#"{"data":[],"pagination":{"next_cursor":null}}"#);
        let client = Client::new(base_url, "ws://127.0.0.1:1").expect("build client");

        let accounts = client.list_all_accounts(None).await.expect("list accounts");

        assert!(accounts.is_empty());
        assert_eq!(
            request_target.recv().expect("the listing sent one request"),
            "/api/v1/accounts?p[s]=1000"
        );
    }

    #[tokio::test]
    async fn request_timeout_fires_when_the_server_never_responds() {
        let client = Client::builder()
            .base_url(silent_server())
            .ws_url("ws://127.0.0.1:1")
            .request_timeout(Duration::from_millis(300))
            .build()
            .expect("build client");

        let start = Instant::now();
        let err = client.health_check().await.expect_err("must not hang");

        match err {
            Error::Http(e) => assert!(e.is_timeout(), "expected a timeout, got {e}"),
            other => panic!("expected Error::Http timeout, got {other}"),
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "returned after {:?}, so the deadline never applied",
            start.elapsed()
        );
    }

    #[test]
    fn builder_reports_the_missing_endpoint() {
        match Client::builder().build() {
            Err(Error::MissingEndpoint(field)) => assert_eq!(field, "base_url"),
            other => panic!("expected a missing base_url, got {other:?}"),
        }

        match Client::builder().base_url("http://localhost:8080").build() {
            Err(Error::MissingEndpoint(field)) => assert_eq!(field, "ws_url"),
            other => panic!("expected a missing ws_url, got {other:?}"),
        }
    }

    #[test]
    fn env_selectors_set_both_endpoints() {
        let client = Client::builder().testnet().build().expect("build client");
        assert_eq!(client.base_url(), "https://indexer.api.testnet.real.xyz");
        assert_eq!(client.ws_url(), "wss://indexer.api.testnet.real.xyz");
    }

    #[test]
    fn an_explicit_url_overrides_the_environment() {
        let client = Client::builder()
            .testnet()
            .base_url("http://localhost:8080")
            .build()
            .expect("build client");
        assert_eq!(client.base_url(), "http://localhost:8080");
        assert_eq!(client.ws_url(), "wss://indexer.api.testnet.real.xyz");
    }

    #[test]
    fn success_payload_parses() {
        let body = br#"{"data":[],"pagination":{"next_cursor":null}}"#;
        let resp: ListMarketsResponse = parse_api_response(StatusCode::OK, body).unwrap();
        assert!(resp.data.is_empty());
        assert_eq!(resp.pagination.next_cursor, None);
    }

    #[test]
    fn drifted_success_payload_names_missing_field() {
        // a 200 body whose schema drifted (pagination dropped) must surface the
        // real serde path, not a masked untagged "did not match any variant"
        let body = br#"{"data":[]}"#;
        let err = parse_api_response::<ListMarketsResponse>(StatusCode::OK, body).unwrap_err();
        let Error::Json(e) = err else {
            panic!("expected Json error, got {err:?}");
        };
        assert!(
            e.to_string().contains("pagination"),
            "error should name the missing field: {e}"
        );
    }

    // an account the registry never registered has no owner and no index: one such row used
    // to fail the whole listing (`invalid type: null, expected a string`)
    #[test]
    fn an_unregistered_account_decodes_without_an_index_or_an_address() {
        let body = br#"{"data":[{"node_state_version":"21793","id":"0xacc","account_object_id":"0xobj","created_at_ms":1792003084156,"registered_at_ms":null,"updated_at_ms":1792003735927,"address":null,"account_index":null,"asset_id":"0x2::usdc::USDC","unrealised_pnl":"0","realised_pnl":"0","equity":"0","margin_allocated_cross_contracts":null,"margin_allocated_isolated_contracts":null,"margin_allocated_orders":null,"available_balance":"0","settled_balances":[{"asset_id":"0x2::usdc::USDC","balance":"12.5"}],"can_deposit":true,"can_withdraw":true,"can_trade":true,"is_rate_limit_exempt":false,"is_deposit_limit_exempt":false,"is_withdrawal_safeguard_exempt":true,"order_indexing_suspended":false,"cooldown_withdrawal_count":0,"cooldown_withdrawal_total":"0","account_withdrawal_count_delay_active":false,"account_cumulative_withdrawal_delay_active":false,"values_refreshed_at_ms":1792003735927,"maker_fee_tier":0,"taker_fee_tier":0,"discount_tier":0}],"pagination":{"next_cursor":null}}"#;

        let resp: ListAccountsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        let [account] = resp.data.as_slice() else {
            panic!("expected one account, got {}", resp.data.len());
        };
        assert_eq!(account.account_index, None);
        assert_eq!(account.address, None);
        assert_eq!(account.registered_at_ms, None);
        assert!(account.is_withdrawal_safeguard_exempt);
        let [balance] = account.settled_balances.as_slice() else {
            panic!("expected one settled balance");
        };
        assert_eq!(balance.asset_id, "0x2::usdc::USDC");
        assert_eq!(balance.balance.to_string(), "12.5");
    }

    // an indexer from before account registrations and settled balances serves neither, nor
    // the safeguard exemption: the account still decodes, with those fields at their defaults
    #[test]
    fn an_account_from_an_older_indexer_decodes_without_the_newer_fields() {
        let body = br#"{"data":[{"node_state_version":"21793","id":"0xacc","account_object_id":"0xobj","created_at_ms":1792003084156,"updated_at_ms":1792003735927,"address":"0xowner","account_index":"3","asset_id":"0x2::usdc::USDC","unrealised_pnl":"0","realised_pnl":"0","equity":"0","margin_allocated_cross_contracts":null,"margin_allocated_isolated_contracts":null,"margin_allocated_orders":null,"available_balance":"0","can_deposit":true,"can_withdraw":true,"can_trade":true,"is_rate_limit_exempt":false,"is_deposit_limit_exempt":false,"order_indexing_suspended":false,"cooldown_withdrawal_count":0,"cooldown_withdrawal_total":"0","account_withdrawal_count_delay_active":false,"account_cumulative_withdrawal_delay_active":false,"values_refreshed_at_ms":1792003735927,"maker_fee_tier":0,"taker_fee_tier":0,"discount_tier":0}],"pagination":{"next_cursor":null}}"#;

        let resp: ListAccountsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        let [account] = resp.data.as_slice() else {
            panic!("expected one account, got {}", resp.data.len());
        };
        assert_eq!(account.account_index.as_deref(), Some("3"));
        assert_eq!(account.address.as_deref(), Some("0xowner"));
        assert_eq!(account.registered_at_ms, None);
        assert!(account.settled_balances.is_empty());
        assert!(!account.is_withdrawal_safeguard_exempt);
        assert!(account.fees.is_empty());
        assert_eq!(account.available_balance_for_trading, None);
        assert_eq!(account.available_balance_for_withdrawals, None);
        assert_eq!(account.equity_cross, None);
        assert_eq!(account.maintenance_margin, None);
    }

    // a cross group with no positive equity has no maintenance margin usage
    #[test]
    fn an_account_decodes_its_margin_totals() {
        let body = br#"{"data":[{"node_state_version":"21793","id":"0xacc","account_object_id":"0xobj","created_at_ms":1792003084156,"registered_at_ms":1792003084156,"updated_at_ms":1792003735927,"address":"0xowner","account_index":"3","asset_id":"0x2::usdc::USDC","unrealised_pnl":"-30","realised_pnl":"0","equity":"100","equity_cross":"-5","equity_isolated":"105","position_mark_notional":"3000","position_mark_notional_cross":"2000","position_mark_notional_isolated":"1000","maintenance_margin":"20","maintenance_margin_usage":null,"margin_allocated_cross_contracts":"40","margin_allocated_isolated_contracts":"100","margin_allocated_orders":"0","available_balance_for_trading":"0","available_balance_for_withdrawals":"0","settled_balances":[],"can_deposit":true,"can_withdraw":true,"can_trade":true,"is_rate_limit_exempt":false,"is_deposit_limit_exempt":false,"is_withdrawal_safeguard_exempt":false,"order_indexing_suspended":false,"cooldown_withdrawal_count":0,"cooldown_withdrawal_total":"0","account_withdrawal_count_delay_active":false,"account_cumulative_withdrawal_delay_active":false,"values_refreshed_at_ms":1792003735927,"fees":[]}],"pagination":{"next_cursor":null}}"#;

        let resp: ListAccountsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        let [account] = resp.data.as_slice() else {
            panic!("expected one account, got {}", resp.data.len());
        };
        assert_eq!(account.equity_cross, Some(dec!(-5)));
        assert_eq!(account.equity_isolated, Some(dec!(105)));
        assert_eq!(account.position_mark_notional, Some(dec!(3000)));
        assert_eq!(account.position_mark_notional_cross, Some(dec!(2000)));
        assert_eq!(account.position_mark_notional_isolated, Some(dec!(1000)));
        assert_eq!(account.maintenance_margin, Some(dec!(20)));
        assert_eq!(account.maintenance_margin_usage, None);
    }

    #[test]
    fn an_account_decodes_its_fees_and_both_available_balances() {
        let body = br#"{"data":[{"node_state_version":"21793","id":"0xacc","account_object_id":"0xobj","created_at_ms":1792003084156,"registered_at_ms":1792003084156,"updated_at_ms":1792003735927,"address":"0xowner","account_index":"3","asset_id":"0x2::usdc::USDC","unrealised_pnl":"0","realised_pnl":"0","equity":"100","margin_allocated_cross_contracts":null,"margin_allocated_isolated_contracts":null,"margin_allocated_orders":null,"available_balance_for_trading":"90","available_balance_for_withdrawals":"75","settled_balances":[],"can_deposit":true,"can_withdraw":true,"can_trade":true,"is_rate_limit_exempt":false,"is_deposit_limit_exempt":false,"is_withdrawal_safeguard_exempt":false,"order_indexing_suspended":false,"cooldown_withdrawal_count":0,"cooldown_withdrawal_total":"0","account_withdrawal_count_delay_active":false,"account_cumulative_withdrawal_delay_active":false,"values_refreshed_at_ms":1792003735927,"fees":[{"fee_config_id":"0xfee","maker":{"tier":3,"rate":"-0.0001","discount":"1"},"taker":{"tier":3,"rate":"0.00036","discount":"0.9"}}]}],"pagination":{"next_cursor":null}}"#;

        let resp: ListAccountsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        let [account] = resp.data.as_slice() else {
            panic!("expected one account, got {}", resp.data.len());
        };
        assert_eq!(account.available_balance_for_trading, Some(dec!(90)));
        assert_eq!(account.available_balance_for_withdrawals, Some(dec!(75)));
        assert_eq!(
            account.fees,
            vec![AccountFees {
                fee_config_id: "0xfee".to_string(),
                maker: AccountFeeRate {
                    tier: 3,
                    rate: dec!(-0.0001),
                    discount: dec!(1),
                },
                taker: AccountFeeRate {
                    tier: 3,
                    rate: dec!(0.00036),
                    discount: dec!(0.9),
                },
            }]
        );
    }

    // the second row is one the indexer stored before v0.34.0, from an engine up to v0.31.x:
    // every field it could not know is null
    #[test]
    fn a_liquidation_page_decodes_a_current_round_and_an_old_one() {
        let body = br#"{"data":[{"liquidation_id":7,"market_id":"0xbtc","account_id":"0xacc","margin_group":"Cross","trigger":"OwnOrder","requested_by":null,"mark_price":"61250.5","cancelled_order_ids":["834604701"],"cancelled_conditional_ids":[],"position_before":{"direction":"Long","size":"0.5","revision":41},"position_after":{"direction":"Long","size":"0.1","revision":42},"outcome":"OnBook","outcome_detail":{"order_id":"834604710","limit_price":"60900","requested":"0.5","filled":"0.4","trade_ids":[834604724,834604725],"takeover":null},"trade_ids":[834604724,834604725],"created_at_ms":1735689600000,"sequencer_tx_hash":"0xstx","node_state_version":"12345678"},{"liquidation_id":6,"market_id":"0xeth","account_id":"0xacc","margin_group":null,"trigger":"Requested","requested_by":"0xreq","mark_price":null,"cancelled_order_ids":null,"cancelled_conditional_ids":null,"position_before":null,"position_after":null,"outcome":"OrdersCancelled","outcome_detail":null,"trade_ids":[],"created_at_ms":1735689500000,"sequencer_tx_hash":null,"node_state_version":"12345600"}],"pagination":{"next_cursor":null}}"#;

        let resp: ListLiquidationsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        assert_eq!(
            resp.data,
            vec![
                Liquidation {
                    node_state_version: "12345678".to_string(),
                    liquidation_id: 7,
                    market_id: "0xbtc".to_string(),
                    account_id: "0xacc".to_string(),
                    margin_group: Some(LiquidationMarginGroup::Cross),
                    trigger: LiquidationTrigger::OwnOrder,
                    requested_by: None,
                    mark_price: Some(dec!(61250.5)),
                    cancelled_order_ids: Some(vec!["834604701".to_string()]),
                    cancelled_conditional_ids: Some(vec![]),
                    position_before: Some(LiquidatedPosition {
                        direction: Some(Direction::Long),
                        size: dec!(0.5),
                        revision: 41,
                    }),
                    position_after: Some(LiquidatedPosition {
                        direction: Some(Direction::Long),
                        size: dec!(0.1),
                        revision: 42,
                    }),
                    outcome: LiquidationOutcome::OnBook,
                    outcome_detail: Some(LiquidationOutcomeDetail::OnBook(
                        LiquidationOnBookClose {
                            order_id: "834604710".to_string(),
                            limit_price: dec!(60900),
                            requested: dec!(0.5),
                            filled: dec!(0.4),
                            trade_ids: vec![834604724, 834604725],
                            takeover: None,
                        }
                    )),
                    trade_ids: vec![834604724, 834604725],
                    created_at_ms: 1735689600000,
                    sequencer_tx_hash: Some("0xstx".to_string()),
                },
                Liquidation {
                    node_state_version: "12345600".to_string(),
                    liquidation_id: 6,
                    market_id: "0xeth".to_string(),
                    account_id: "0xacc".to_string(),
                    margin_group: None,
                    trigger: LiquidationTrigger::Requested,
                    requested_by: Some("0xreq".to_string()),
                    mark_price: None,
                    cancelled_order_ids: None,
                    cancelled_conditional_ids: None,
                    position_before: None,
                    position_after: None,
                    outcome: LiquidationOutcome::OrdersCancelled,
                    outcome_detail: None,
                    trade_ids: vec![],
                    created_at_ms: 1735689500000,
                    sequencer_tx_hash: None,
                },
            ]
        );
    }

    // the closes carry no tag: a takeover payload also satisfies the insurance close once its
    // `reason` and `buffer` are ignored, so decoding it as a takeover pins the variant order. An
    // on-book close nests a takeover, which must stay inside the `OnBook` variant. A debt cover
    // shares `fund` and `shortfall` with the insurance close and lacks its `liquidator_id`.
    #[test]
    fn each_liquidation_close_decodes_to_its_own_variant() {
        let on_book = r#"{"order_id":"834604710","limit_price":"60900","requested":"0.5","filled":"0.4","trade_ids":[834604724],"takeover":{"reason":"Backstop","liquidator_id":"0xliq","trade_id":834604725,"size":"0.1","price":"60800","buffer":"2.5"}}"#;
        let takeover = r#"{"reason":"LargePosition","liquidator_id":"0xliq","trade_id":834604724,"size":"0.5","price":"61100","buffer":"12.5"}"#;
        let insurance = r#"{"liquidator_id":"0xliq","trade_id":834604724,"size":"0.5","price":"61100","fund":"0xfund","shortfall":"40"}"#;
        let adl = r#"{"price":null,"debt":"40","fills":[{"counterparty_id":"0xcp","trade_id":834604724,"size":"0.25"}]}"#;
        let debt_cover = r#"{"fund":"0xfund","shortfall":"0.069228"}"#;

        assert_eq!(
            json::from_str::<LiquidationOutcomeDetail>(on_book).unwrap(),
            LiquidationOutcomeDetail::OnBook(LiquidationOnBookClose {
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
            })
        );
        assert_eq!(
            json::from_str::<LiquidationOutcomeDetail>(takeover).unwrap(),
            LiquidationOutcomeDetail::Takeover(LiquidationTakeoverClose {
                reason: LiquidationTakeoverReason::LargePosition,
                liquidator_id: "0xliq".to_string(),
                trade_id: 834604724,
                size: dec!(0.5),
                price: dec!(61100),
                buffer: Some(dec!(12.5)),
            })
        );
        assert_eq!(
            json::from_str::<LiquidationOutcomeDetail>(insurance).unwrap(),
            LiquidationOutcomeDetail::InsuranceTakeover(LiquidationInsuranceClose {
                liquidator_id: "0xliq".to_string(),
                trade_id: 834604724,
                size: dec!(0.5),
                price: dec!(61100),
                fund: Some("0xfund".to_string()),
                shortfall: Some(dec!(40)),
            })
        );
        assert_eq!(
            json::from_str::<LiquidationOutcomeDetail>(adl).unwrap(),
            LiquidationOutcomeDetail::Adl(LiquidationAdlClose {
                price: None,
                debt: Some(dec!(40)),
                fills: vec![LiquidationAdlFill {
                    counterparty_id: "0xcp".to_string(),
                    trade_id: 834604724,
                    size: dec!(0.25),
                }],
            })
        );
        assert_eq!(
            json::from_str::<LiquidationOutcomeDetail>(debt_cover).unwrap(),
            LiquidationOutcomeDetail::DebtCover(LiquidationDebtCover {
                fund: "0xfund".to_string(),
                shortfall: dec!(0.069228),
            })
        );
    }

    // the spec's example: a session with its own settings, and a holiday session that keeps the
    // base settings
    #[test]
    fn trading_sessions_decode_with_and_without_settings() {
        let sessions = r#"[{"name":"weekday","schedule":[{"priority":1,"hours":"Mo-Fr 09:30-16:00","timezone":"America/New_York","valid_from_ms":null,"valid_until_ms":null}],"settings":{"trading_bound":"0.05","low_liquidity_cutoff_fraction":"0.5","sla_target_fraction":"0.9","overall_targets":[{"distance_from_mid_bps":10,"target_notional":"100000"}],"market_maker_targets":[{"distance_from_mid_bps":10,"target_notional":"50000"}]}},{"name":"holiday","schedule":[{"priority":0,"hours":"2026 Dec 25; 2027 Jan 01","timezone":"America/New_York","valid_from_ms":1798156800000,"valid_until_ms":null}],"settings":null}]"#;

        assert_eq!(
            json::from_str::<Vec<MarketTradingSession>>(sessions).unwrap(),
            vec![
                MarketTradingSession {
                    name: "weekday".to_string(),
                    schedule: vec![MarketTradingSessionRule {
                        priority: 1,
                        hours: "Mo-Fr 09:30-16:00".to_string(),
                        timezone: "America/New_York".to_string(),
                        valid_from_ms: None,
                        valid_until_ms: None,
                    }],
                    settings: Some(MarketTradingSessionSettings {
                        trading_bound: dec!(0.05),
                        low_liquidity_cutoff_fraction: dec!(0.5),
                        sla_target_fraction: dec!(0.9),
                        overall_targets: vec![LiquidityStep {
                            distance_from_mid_bps: 10,
                            target_notional: dec!(100000),
                        }],
                        market_maker_targets: vec![LiquidityStep {
                            distance_from_mid_bps: 10,
                            target_notional: dec!(50000),
                        }],
                    }),
                },
                MarketTradingSession {
                    name: "holiday".to_string(),
                    schedule: vec![MarketTradingSessionRule {
                        priority: 0,
                        hours: "2026 Dec 25; 2027 Jan 01".to_string(),
                        timezone: "America/New_York".to_string(),
                        valid_from_ms: Some(1798156800000),
                        valid_until_ms: None,
                    }],
                    settings: None,
                },
            ]
        );
    }

    fn account_event_kind(event: &AccountEvent) -> AccountEventType {
        return match event {
            AccountEvent::DepositCompleted(_) => AccountEventType::DepositCompleted,
            AccountEvent::WithdrawalRequested(_) => AccountEventType::WithdrawalRequested,
            AccountEvent::WithdrawalCompleted(_) => AccountEventType::WithdrawalCompleted,
            AccountEvent::WithdrawalRejected(_) => AccountEventType::WithdrawalRejected,
            AccountEvent::OrderLiquidationCompleted(_) => {
                AccountEventType::OrderLiquidationCompleted
            }
            AccountEvent::BackstopLiquidationCompleted(_) => {
                AccountEventType::BackstopLiquidationCompleted
            }
            AccountEvent::PositionAutoDeleveraged(_) => AccountEventType::PositionAutoDeleveraged,
            AccountEvent::PartialLiquidationCompleted(_) => {
                AccountEventType::PartialLiquidationCompleted
            }
        };
    }

    // `data` carries no tag: every shape must land in the variant its envelope's `type` names
    #[test]
    fn every_account_event_decodes_to_the_variant_its_type_names() {
        let body = br#"{"data":[{"type":"DepositCompleted","version":1,"data":{"id":"0001","settlement_tx_hash":"0xdep","account_id":"0xacc","amount":"1000.5","deposited_at_ms":1735689600000,"node_state_version":"12345678"}},{"type":"WithdrawalRequested","version":1,"data":{"account_id":"0xacc","nonce":4,"amount_requested":"500","initiated_at_ms":1735689650000,"release_at_timestamp_ms":1735689650000,"request_tx_hash":"0xreq"}},{"type":"WithdrawalCompleted","version":1,"data":{"account_id":"0xacc","nonce":4,"amount_withdrawn":"500","completion_status":"Success","completed_at_ms":1735689700000,"completion_tx_hash":"0xdone"}},{"type":"WithdrawalRejected","version":1,"data":{"account_id":"0xacc","nonce":5,"amount_requested":"200","status":"Expired","completion_status":null,"completed_at_ms":1735689750000,"completion_tx_hash":"0xexp"}},{"type":"OrderLiquidationCompleted","version":1,"data":{"liquidation_id":12,"market_id":"0xbtc","account_id":"0xacc","cancelled_order_ids":["834604701"],"created_at_ms":1735689800000,"sequencer_tx_hash":"0xstx12"}},{"type":"BackstopLiquidationCompleted","version":1,"data":{"liquidation_id":13,"market_id":"0xbtc","account_id":"0xacc","outcome":"Takeover","outcome_detail":{"reason":"Backstop","liquidator_id":"0xliq","trade_id":834604724,"size":"2.5","price":"61200","buffer":null},"position_before":{"direction":"Long","size":"2.5","revision":7},"created_at_ms":1735689850000,"sequencer_tx_hash":null}},{"type":"PositionAutoDeleveraged","version":1,"data":{"liquidation_id":15,"market_id":"0xbtc","account_id":"0xcpty","trade_id":834604726,"size":"1.5","price":"60500","mark_price":"60720.5","debt_share":"3.75","position_before":{"direction":"Short","size":"4","revision":18},"position_after":{"direction":"Short","size":"2.5","revision":19},"created_at_ms":1735689875000,"sequencer_tx_hash":"0xstx15"}},{"type":"PartialLiquidationCompleted","version":1,"data":{"liquidation_id":14,"market_id":"0xbtc","account_id":"0xacc","position_before":{"direction":"Long","size":"0.5","revision":41},"position_after":{"direction":"Long","size":"0.1","revision":42},"outcome_detail":{"order_id":"834604710","limit_price":"60900","requested":"0.5","filled":"0.4","trade_ids":[834604724,834604725],"takeover":null},"created_at_ms":1735689900000,"sequencer_tx_hash":"0xstx14"}}],"pagination":{"next_cursor":null}}"#;

        let resp: ListAccountEventsResponse = parse_api_response(StatusCode::OK, body).unwrap();

        let decoded: Vec<AccountEventType> = resp
            .data
            .iter()
            .map(|e| account_event_kind(&e.data))
            .collect();
        let tagged: Vec<AccountEventType> =
            resp.data.iter().map(|e| e.event_type.clone()).collect();
        assert_eq!(decoded, tagged);
        assert_eq!(
            tagged,
            vec![
                AccountEventType::DepositCompleted,
                AccountEventType::WithdrawalRequested,
                AccountEventType::WithdrawalCompleted,
                AccountEventType::WithdrawalRejected,
                AccountEventType::OrderLiquidationCompleted,
                AccountEventType::BackstopLiquidationCompleted,
                AccountEventType::PositionAutoDeleveraged,
                AccountEventType::PartialLiquidationCompleted,
            ]
        );
        assert_eq!(
            resp.data[3].data,
            AccountEvent::WithdrawalRejected(WithdrawalRejected {
                account_id: "0xacc".to_string(),
                nonce: 5,
                amount_requested: dec!(200),
                status: WithdrawalStatus::Expired,
                completion_status: None,
                completed_at_ms: 1735689750000,
                completion_tx_hash: "0xexp".to_string(),
            })
        );
        assert_eq!(
            resp.data[4].data,
            AccountEvent::OrderLiquidationCompleted(OrderLiquidationCompleted {
                liquidation_id: 12,
                market_id: "0xbtc".to_string(),
                account_id: "0xacc".to_string(),
                cancelled_order_ids: vec!["834604701".to_string()],
                created_at_ms: 1735689800000,
                sequencer_tx_hash: Some("0xstx12".to_string()),
            })
        );
        assert_eq!(
            resp.data[6].data,
            AccountEvent::PositionAutoDeleveraged(PositionAutoDeleveraged {
                liquidation_id: 15,
                market_id: "0xbtc".to_string(),
                account_id: "0xcpty".to_string(),
                trade_id: 834604726,
                size: dec!(1.5),
                price: dec!(60500),
                mark_price: Some(dec!(60720.5)),
                debt_share: Some(dec!(3.75)),
                position_before: Some(LiquidatedPosition {
                    direction: Some(Direction::Short),
                    size: dec!(4),
                    revision: 18,
                }),
                position_after: Some(LiquidatedPosition {
                    direction: Some(Direction::Short),
                    size: dec!(2.5),
                    revision: 19,
                }),
                created_at_ms: 1735689875000,
                sequencer_tx_hash: Some("0xstx15".to_string()),
            })
        );
        assert_eq!(
            resp.data[7].data,
            AccountEvent::PartialLiquidationCompleted(PartialLiquidationCompleted {
                liquidation_id: 14,
                market_id: "0xbtc".to_string(),
                account_id: "0xacc".to_string(),
                position_before: Some(LiquidatedPosition {
                    direction: Some(Direction::Long),
                    size: dec!(0.5),
                    revision: 41,
                }),
                position_after: Some(LiquidatedPosition {
                    direction: Some(Direction::Long),
                    size: dec!(0.1),
                    revision: 42,
                }),
                outcome_detail: LiquidationOnBookClose {
                    order_id: "834604710".to_string(),
                    limit_price: dec!(60900),
                    requested: dec!(0.5),
                    filled: dec!(0.4),
                    trade_ids: vec![834604724, 834604725],
                    takeover: None,
                },
                created_at_ms: 1735689900000,
                sequencer_tx_hash: Some("0xstx14".to_string()),
            })
        );
    }

    #[tokio::test]
    async fn account_events_listing_requests_the_accounts_feed() {
        let (base_url, request_target) =
            one_shot_server(r#"{"data":[],"pagination":{"next_cursor":null}}"#);
        let client = Client::new(base_url, "ws://127.0.0.1:1").expect("build client");

        let events = client
            .list_all_account_events("0xacc")
            .await
            .expect("list account events");

        assert!(events.is_empty());
        assert_eq!(
            request_target.recv().expect("the listing sent one request"),
            "/api/v1/accounts/0xacc/events?p[s]=1000"
        );
    }

    #[tokio::test]
    async fn liquidation_filters_send_the_requester_and_outcome_names() {
        let (base_url, request_target) =
            one_shot_server(r#"{"data":[],"pagination":{"next_cursor":null}}"#);
        let client = Client::new(base_url, "ws://127.0.0.1:1").expect("build client");
        let filters = ListLiquidationsFilters::new()
            .requested_by_ids(["0xreq"])
            .outcomes([LiquidationOutcome::Adl, LiquidationOutcome::OnBook]);

        client
            .list_all_liquidations(Some(filters))
            .await
            .expect("list liquidations");

        assert_eq!(
            request_target.recv().expect("the listing sent one request"),
            "/api/v1/liquidations?p[s]=1000&f[requested_by_ids]=0xreq&f[outcomes]=Adl,OnBook"
        );
    }

    #[tokio::test]
    async fn fill_filter_sends_the_sequencer_tx_hash() {
        let (base_url, request_target) =
            one_shot_server(r#"{"data":[],"pagination":{"next_cursor":null}}"#);
        let client = Client::new(base_url, "ws://127.0.0.1:1").expect("build client");
        let filters = ListFillsFilters::new().sequencer_tx_hash("0xstx");

        client
            .list_all_fills("0xacc", Some(filters))
            .await
            .expect("list fills");

        assert_eq!(
            request_target.recv().expect("the listing sent one request"),
            "/api/v1/accounts/0xacc/fills?p[s]=1000&f[sequencer_tx_hash]=0xstx"
        );
    }

    #[test]
    fn a_markets_sequencer_status_is_read_from_its_trading_mode() {
        let current = r#"{"sequencer_status":1,"effective_mode":"ContinuousTrading","dex_global":{"mode":"ContinuousTrading","schedule":[]},"admin":{"mode":"ContinuousTrading","schedule":[]},"system":[],"next_effective_mode":null,"next_effective_mode_at_ms":null}"#;
        let mode: MarketTradingMode = json::from_str(current).unwrap();
        assert_eq!(mode.sequencer_status, 1);

        // an indexer from before the move carried the bitset on the market instead
        let older = r#"{"effective_mode":"ContinuousTrading","dex_global":{"mode":"ContinuousTrading","schedule":[]},"admin":{"mode":"ContinuousTrading","schedule":[]},"system":[],"next_effective_mode":null}"#;
        let mode: MarketTradingMode = json::from_str(older).unwrap();
        assert_eq!(mode.sequencer_status, 0);
    }

    #[test]
    fn error_envelope_maps_to_api_error() {
        let body = br#"{"error":{"code":"EntityNotFound","message":"nope","detail":"d"}}"#;
        let err =
            parse_api_response::<ListMarketsResponse>(StatusCode::NOT_FOUND, body).unwrap_err();
        let Error::Api(api) = err else {
            panic!("expected Api error, got {err:?}");
        };
        assert_eq!(api.code, Code::EntityNotFound);
        assert_eq!(api.message, "nope");
        assert_eq!(api.detail, "d");
    }

    #[test]
    fn empty_body_500_maps_to_status() {
        let err = parse_api_response::<ListMarketsResponse>(StatusCode::INTERNAL_SERVER_ERROR, b"")
            .unwrap_err();
        let Error::Status { status, .. } = err else {
            panic!("expected Status error, got {err:?}");
        };
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
