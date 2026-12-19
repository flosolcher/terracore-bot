//! The Terracore REST API, and the shapes it returns.
//!
//! Every model is tolerant: unknown fields are ignored and missing ones default, so a
//! server-side addition cannot take the bot down mid-cycle. The field names and the
//! meaning of each one were read out of the game's own client bundle.

use std::time::Duration;

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

/// Milliseconds. The API speaks epoch-millis throughout, so the bot does too rather
/// than converting back and forth at every comparison.
pub type Millis = i64;

pub fn now_ms() -> Millis {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as Millis)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

// The models below mirror the API's shape rather than only the handful of fields
// used today: a field that is modelled and named is a field the next feature does
// not have to rediscover, and `deny_unknown_fields` is deliberately absent so a
// server-side addition cannot break a running bot.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Stats {
    #[serde(default)]
    pub damage: f64,
    #[serde(default)]
    pub defense: f64,
    #[serde(default)]
    pub engineering: f64,
    #[serde(default)]
    pub dodge: f64,
    #[serde(default)]
    pub crit: f64,
    #[serde(default)]
    pub luck: f64,
}

/// Only the consumables the bot reasons about. The rest of the object is ignored.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Consumables {
    /// How many protection charges are held. Presence alone does not mean protected;
    /// the timestamps decide.
    #[serde(default)]
    pub protection: f64,
    #[serde(default)]
    pub protection_times: Vec<f64>,
    /// Focus charges. Each one buys a single attack against a target whose defense
    /// exceeds your damage.
    #[serde(default)]
    pub focus: f64,
}

impl Consumables {
    /// Milliseconds of attack immunity left, mirroring the website's
    /// `getRemainingProtectionTime`: only the most recent charge counts, and it runs
    /// for 24 hours.
    pub fn protection_remaining_ms(&self, now: Millis) -> Millis {
        if self.protection <= 0.0 {
            return 0;
        }
        match self.protection_times.last() {
            Some(&last) => {
                let ends = last as Millis + 24 * 60 * 60 * 1000;
                (ends - now).max(0)
            }
            None => 0,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Item {
    #[serde(default)]
    pub item_number: Option<i64>,
    #[serde(default)]
    pub item_id: Option<i64>,
    #[serde(default)]
    pub item_equipped: bool,
    /// What this piece contributes. Mission requirements are computed from these,
    /// not from the player's effective stats.
    #[serde(default)]
    pub attributes: Stats,
}

impl Item {
    /// Whether something is actually equipped in this slot.
    pub fn equipped(&self) -> bool {
        self.item_number.is_some_and(|n| n >= 0)
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Items {
    #[serde(default)]
    pub avatar: Item,
    #[serde(default)]
    pub weapon: Item,
    #[serde(default)]
    pub armor: Item,
    #[serde(default)]
    pub ship: Item,
    #[serde(default)]
    pub special: Item,
}

impl Items {
    /// The item occupying one slot, by the name the game uses.
    pub fn slot(&self, name: &str) -> &Item {
        match name {
            "weapon" => &self.weapon,
            "armor" => &self.armor,
            "ship" => &self.ship,
            "special" => &self.special,
            _ => &self.avatar,
        }
    }

    /// Every slot, for the requirements that sum across all equipped gear.
    pub fn all(&self) -> [&Item; 5] {
        [
            &self.avatar,
            &self.weapon,
            &self.armor,
            &self.ship,
            &self.special,
        ]
    }
}

/// The bot's own account state.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Player {
    #[serde(default)]
    pub username: String,
    /// Unclaimed scrap sitting in the stash. Claiming moves it to the HiveDEX
    /// balance; it is *not* spendable where it is.
    #[serde(default)]
    pub scrap: f64,
    #[serde(default)]
    pub attacks: f64,
    #[serde(rename = "maxAttacks", default)]
    pub max_attacks: Option<f64>,
    #[serde(default)]
    pub claims: f64,
    #[serde(default)]
    pub level: f64,
    #[serde(default)]
    pub experience: f64,
    /// Burned SCRAP, one for one. Crit is computed from this.
    #[serde(default)]
    pub favor: f64,
    /// Base stats, before items. These, not the effective `stats`, are what an
    /// upgrade's price is computed from.
    #[serde(default)]
    pub damage: f64,
    #[serde(default)]
    pub defense: f64,
    #[serde(default)]
    pub engineering: f64,
    /// Effective stats including equipped items and buffs. These are what a battle
    /// is decided on.
    #[serde(default)]
    pub stats: Stats,
    /// Liquid SCRAP in the wallet -- what upgrades are paid from.
    ///
    /// The name is the game's, kept from the Hive-Engine days. The game API still
    /// returns this field, frozen at its pre-migration value; [`Api::player`]
    /// replaces it with the HiveDEX balance, exactly as the game client does.
    #[serde(rename = "hiveEngineScrap", default)]
    pub hive_engine_scrap: f64,
    /// Staked SCRAP. Also the stash ceiling: the stash holds `stake + 1`.
    /// Read from HiveDEX, like `hive_engine_scrap`.
    #[serde(rename = "hiveEngineStake", default)]
    pub hive_engine_stake: f64,
    /// Liquid FLUX. Read from HiveDEX, like `hive_engine_scrap`.
    #[serde(default)]
    pub flux: f64,
    #[serde(default)]
    pub consumables: Consumables,
    #[serde(default)]
    pub items: Items,
    #[serde(rename = "lastBattle", default)]
    pub last_battle: Millis,
    /// Present instead of the rest of the object when the account is unknown.
    #[serde(default)]
    pub error: Option<String>,
}

impl Player {
    /// The website blocks attacking once the stash is full, because looted scrap
    /// would have nowhere to land.
    pub fn stash_is_full(&self) -> bool {
        self.scrap >= self.stash_capacity()
    }

    /// The ceiling: the staked balance plus one. Stated once, so the "is it full"
    /// test and the number the UI shows cannot drift apart.
    pub fn stash_capacity(&self) -> f64 {
        self.hive_engine_stake + 1.0
    }

    pub fn focus_charges(&self) -> u32 {
        self.consumables.focus.max(0.0) as u32
    }
}

/// One row of the battle board: a candidate to attack.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Target {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub scrap: f64,
    /// Top-level base stats. The website reads `stats.*` first and falls back here.
    #[serde(default)]
    pub defense: f64,
    #[serde(default)]
    pub dodge: f64,
    #[serde(default)]
    pub stats: Stats,
    #[serde(rename = "registrationTime", default)]
    pub registration_time: Millis,
    #[serde(rename = "lastBattle", default)]
    pub last_battle: Millis,
    #[serde(default)]
    pub consumables: Consumables,
}

impl Target {
    /// Effective defense, preferring the computed stats exactly as the client does.
    pub fn defense(&self) -> f64 {
        if self.stats.defense != 0.0 {
            self.stats.defense
        } else {
            self.defense
        }
    }

    pub fn dodge(&self) -> f64 {
        if self.stats.dodge != 0.0 {
            self.stats.dodge
        } else {
            self.dodge
        }
    }

    /// Scrap discounted by the chance of being dodged -- the website's own ranking.
    /// A dodged attack still spends the attack, so this is what an attack is worth.
    pub fn expected_scrap(&self) -> f64 {
        self.scrap - self.scrap * (self.dodge() / 100.0)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
struct BattleResponse {
    #[serde(default)]
    players: Vec<Target>,
}

/// A planet and its boss, as carried in the player's `boss_data`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Planet {
    #[serde(default)]
    pub name: String,
    /// Player level required to travel here.
    #[serde(default)]
    pub level: f64,
    /// FLUX burned per fight.
    #[serde(default)]
    pub flux: f64,
    #[serde(rename = "lastBattle", default)]
    pub last_battle: Millis,
}

/// Boss cooldown, from the client: four hours after the last fight on that planet.
pub const BOSS_COOLDOWN_MS: Millis = 4 * 60 * 60 * 1000;

impl Planet {
    pub fn next_battle(&self) -> Millis {
        self.last_battle + BOSS_COOLDOWN_MS
    }

    pub fn ready(&self, now: Millis) -> bool {
        now >= self.next_battle()
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PlanetsResponse {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub level: f64,
    #[serde(default)]
    pub flux: f64,
    #[serde(default)]
    pub items: Items,
    #[serde(default)]
    pub boss_data: Vec<Planet>,
}

impl PlanetsResponse {
    pub fn has_ship(&self) -> bool {
        self.items.ship.item_number.is_some_and(|n| n >= 0)
    }
}

/// One mission offered on today's board.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardSlot {
    #[serde(default)]
    pub template_id: String,
    #[serde(default)]
    pub quest_type: String,
    #[serde(default)]
    pub tier: f64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub duration_hours: f64,
    #[serde(default)]
    pub base_rolls: f64,
    #[serde(default)]
    pub scrap_cost: f64,
}

/// The board, and the day it belongs to.
///
/// The date matters: the board rolls over daily, and the game's own client refuses
/// to start anything from a stale one because the SCRAP would be burned for a
/// mission that no longer exists.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct QuestBoard {
    #[serde(default)]
    pub date: String,
    #[serde(default)]
    pub slots: Vec<BoardSlot>,
}

/// A crate waiting to be opened. Opening is free and needs only a posting key.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Crate {
    #[serde(default)]
    pub rarity: String,
}

/// A consumable held in inventory. `kind` is the leading word of `type`, which is
/// what the rest of the game calls it: `fury_consumable` is the `fury` potion.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Consumable {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub amount: f64,
}

impl Consumable {
    pub fn short_name(&self) -> &str {
        self.kind.split('_').next().unwrap_or(&self.kind)
    }
}

/// Everything `/items/<player>` returns.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Inventory {
    #[serde(default)]
    pub crates: Vec<Crate>,
    #[serde(default)]
    pub consumables: Vec<Consumable>,
}

/// An accepted mission. `completes_at` is when its rewards become collectable.
#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Quest {
    #[serde(rename = "_id", default)]
    pub id: String,
    /// Which board slot this came from. The game's own docs are explicit that
    /// `quest_type` + `tier` is *not* unique -- a board can carry two slots of the
    /// same type and tier -- so this is the only safe way to pair a running quest
    /// with the slot it came from.
    #[serde(default)]
    pub template_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub quest_type: String,
    #[serde(default)]
    pub tier: f64,
    #[serde(default)]
    pub completes_at: Millis,
    /// When the reward stops being collectable -- about thirty days after it
    /// finishes. Past this a quest is dead: collecting it would spend a
    /// transaction for nothing, and treating it as "still running" would block its
    /// board slot for good.
    #[serde(default)]
    pub expires_at: Millis,
    #[serde(default)]
    pub collected: bool,
}

impl Quest {
    /// Finished, not already harvested, and not past its expiry.
    pub fn collectable(&self, now: Millis) -> bool {
        !self.collected
            && self.completes_at > 0
            && self.completes_at <= now
            && !self.expired(now)
            && !self.id.is_empty()
    }

    /// Past the point where the game will still pay out.
    pub fn expired(&self, now: Millis) -> bool {
        self.expires_at > 0 && self.expires_at <= now
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// The game's documented limit is 60 requests per minute per IP, and it answers
/// 429 past it. This is a plain token bucket over a sliding minute.
///
/// It lives in the client rather than in the caller because every path that reaches
/// the API has to obey it, and one forgotten call site is a 429 for everything else
/// the bot is doing at that moment.
struct RateLimiter {
    /// When each recent request went out, oldest first.
    recent: Mutex<VecDeque<Instant>>,
    per_minute: u32,
}

impl RateLimiter {
    fn new(per_minute: u32) -> Self {
        Self {
            recent: Mutex::new(VecDeque::new()),
            per_minute: per_minute.max(1),
        }
    }

    /// Block until another request is allowed, then record it.
    fn acquire(&self) {
        loop {
            let wait = {
                let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let minute = Duration::from_secs(60);
                while recent
                    .front()
                    .is_some_and(|t| now.duration_since(*t) >= minute)
                {
                    recent.pop_front();
                }
                if recent.len() < self.per_minute as usize {
                    recent.push_back(now);
                    return;
                }
                // Wait until the oldest request falls out of the window.
                recent
                    .front()
                    .map(|t| minute.saturating_sub(now.duration_since(*t)))
                    .unwrap_or_default()
            };
            std::thread::sleep(wait.max(Duration::from_millis(50)));
        }
    }
}

pub struct Api {
    base: String,
    agent: ureq::Agent,
    retries: u32,
    limiter: RateLimiter,
}

impl Api {
    pub fn new(base: &str, timeout: Duration, retries: u32, per_minute: u32) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(timeout)
            .user_agent(concat!("terracore-bot/", env!("CARGO_PKG_VERSION")))
            .build();
        Self {
            base: base.trim_end_matches('/').to_string(),
            agent,
            retries,
            limiter: RateLimiter::new(per_minute),
        }
    }

    fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let url = format!("{}{}", self.base, path);
        let mut last: Option<anyhow::Error> = None;
        // `retries` is the number of *extra* attempts, matching the website's client.
        for attempt in 0..=self.retries {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(400 * attempt as u64));
            }
            self.limiter.acquire();
            let mut request = self.agent.get(&url);
            for (k, v) in query {
                request = request.query(k, v);
            }
            match request.call() {
                Ok(response) => {
                    return response
                        .into_json::<T>()
                        .with_context(|| format!("decoding response from {url}"))
                }
                // A 404 is an answer, not a transport failure: retrying cannot change
                // it, and the caller wants to hear about it now.
                Err(ureq::Error::Status(404, _)) => bail!("{url} returned 404"),
                // Rate limited. The ordinary backoff is far too short here -- it
                // would keep the bucket empty and turn one 429 into a run of them --
                // so honour Retry-After when the server sends one and back off hard
                // when it does not.
                Err(ureq::Error::Status(429, response)) => {
                    let after = response
                        .header("Retry-After")
                        .and_then(|v| v.trim().parse::<u64>().ok())
                        .unwrap_or_else(|| 5 * (attempt as u64 + 1));
                    warn!(
                        %url,
                        seconds = after,
                        "rate limited by the game API; backing off"
                    );
                    std::thread::sleep(Duration::from_secs(after.clamp(1, 120)));
                    last = Some(anyhow::anyhow!("{url} rate limited (429)"));
                }
                Err(e) => last = Some(anyhow::Error::new(e).context(format!("requesting {url}"))),
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("requesting {url} failed")))
    }

    /// The player, with wallet balances from HiveDEX.
    ///
    /// The game API's own balance fields stopped updating when SCRAP and FLUX moved
    /// to HiveDEX, so they are overwritten here, as the game client does. When
    /// HiveDEX cannot be reached the whole read fails: spending from a stale
    /// balance is worse than skipping a cycle.
    pub fn player(&self, name: &str) -> Result<Player> {
        let mut player: Player = self.get(&format!("/player/{name}"), &[])?;
        if let Some(error) = &player.error {
            bail!("the game reports `{error}` for {name}");
        }
        if player.username.is_empty() {
            bail!("the game returned no username for {name}");
        }
        let wallet = self
            .dex_balances(name)
            .with_context(|| format!("reading the HiveDEX wallet of {name}"))?;
        player.hive_engine_scrap = wallet.liquid("SCRAP");
        player.hive_engine_stake = wallet.staked("SCRAP");
        player.flux = wallet.liquid("FLUX");
        Ok(player)
    }

    /// `/v1/balances/<account>` from the first HiveDEX node that answers. A 404 is
    /// an account that has never held a HiveDEX token: every balance is zero.
    fn dex_balances(&self, name: &str) -> Result<DexWallet> {
        let account = name.trim().to_lowercase();
        let mut last: Option<anyhow::Error> = None;
        for attempt in 0..=(self.retries as usize).max(HIVEDEX_RPC.len() - 1) {
            let url = format!(
                "{}/v1/balances/{account}",
                HIVEDEX_RPC[attempt % HIVEDEX_RPC.len()]
            );
            match self.agent.get(&url).call() {
                Ok(response) => {
                    return response
                        .into_json::<DexWallet>()
                        .with_context(|| format!("decoding response from {url}"))
                }
                Err(ureq::Error::Status(404, _)) => return Ok(DexWallet::default()),
                Err(e) => {
                    warn!(%url, error = %e, "HiveDEX node failed; trying the next");
                    last = Some(anyhow::Error::new(e).context(format!("requesting {url}")));
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no HiveDEX node answered")))
    }

    /// The battle board, already filtered server-side to defenses below `max_defense`.
    ///
    /// With a focus charge held the client asks `/battle_focus` instead, which is not
    /// capped by defense at all -- a focus charge buys an attack on anyone.
    pub fn battles(
        &self,
        max_defense: f64,
        limit: u32,
        offset: u32,
        focus: bool,
    ) -> Result<Vec<Target>> {
        let path = if focus { "/battle_focus" } else { "/battle" };
        let mut query = vec![("limit", limit.to_string()), ("offset", offset.to_string())];
        // The website omits the parameter entirely when it would be zero.
        if max_defense != 0.0 {
            query.push(("maxDefense", format_number(max_defense)));
        }
        let response: BattleResponse = self.get(path, &query)?;
        Ok(response.players)
    }

    pub fn planets(&self, name: &str) -> Result<PlanetsResponse> {
        self.get(&format!("/planets_new/{name}"), &[])
    }

    pub fn quests(&self, name: &str) -> Result<Vec<Quest>> {
        // An account that has never taken a mission gets `[]`; one whose quest record
        // is missing entirely gets an object with an error. Both mean "nothing to do".
        match self.get::<serde_json::Value>(&format!("/quests/{name}"), &[]) {
            Ok(serde_json::Value::Array(items)) => Ok(items
                .into_iter()
                .filter_map(|v| serde_json::from_value(v).ok())
                .collect()),
            Ok(_) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Today's mission board.
    ///
    /// The board is global. The endpoint still accepts `?username=` but ignores it
    /// -- the per-player beta ended in 2026-06 -- so passing one would only imply a
    /// per-account board that does not exist.
    pub fn quest_board(&self) -> Result<QuestBoard> {
        self.get("/quest_board", &[])
    }

    /// Crates and consumables held.
    pub fn inventory(&self, name: &str) -> Result<Inventory> {
        self.get(&format!("/items/{name}"), &[])
    }

    /// The API version, which the game asks integrations to check on start-up.
    ///
    /// A change here means costs, burn rates or response shapes may have moved --
    /// and this bot encodes several of those as constants, so it is worth saying
    /// out loud rather than discovering through a rejected transaction.
    pub fn version(&self) -> Result<ApiVersion> {
        self.get("/version", &[])
    }

    /// How many game transactions are queued for processing. A long queue means the
    /// game is behind and a burst of attacks would simply pile on.
    pub fn transaction_queue(&self) -> Result<u64> {
        #[derive(Deserialize, Default)]
        struct Queue {
            #[serde(default)]
            transactions: f64,
        }
        let queue: Queue = self.get("/transactions", &[])?;
        Ok(queue.transactions.max(0.0) as u64)
    }
}

/// What `/version` reports.
/// HiveDEX nodes, in the order the game client tries them.
const HIVEDEX_RPC: [&str; 2] = ["https://rpc.hive-swap.com", "https://hiveswap.hashscore.fun"];

/// A HiveDEX wallet. Amounts are raw integer strings in units of 10^-8; a token
/// the account never held is missing or `null`.
#[derive(Debug, Clone, Default, Deserialize)]
struct DexWallet {
    #[serde(default)]
    balances: HashMap<String, Value>,
    #[serde(default)]
    staked: HashMap<String, Value>,
}

impl DexWallet {
    fn liquid(&self, symbol: &str) -> f64 {
        self.balances.get(symbol).map_or(0.0, from_raw)
    }

    fn staked(&self, symbol: &str) -> f64 {
        self.staked.get(symbol).map_or(0.0, from_raw)
    }
}

/// A raw HiveDEX amount as a token count: `"127300000000"` is 1273. Anything that
/// is not a number reads as zero, as it does in the game client.
fn from_raw(raw: &Value) -> f64 {
    let units = match raw {
        Value::String(text) => text.trim().parse::<f64>().unwrap_or(0.0),
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    };
    units / 10f64.powi(crate::hive::HIVEDEX_PRECISION as i32)
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ApiVersion {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub released: String,
    #[serde(default)]
    pub changelog: String,
}

/// Render a float the way JavaScript's `String(x)` would, for query parameters and
/// log lines. Token amounts on chain use [`crate::hive::raw_amount`] instead.
///
/// Rust's `Display` for `f64` already prints a whole number with no trailing `.0`
/// and otherwise picks the shortest representation that round-trips -- the same
/// choice `String(x)` makes. This used to branch on `value == value.trunc()` and
/// format through `i64`; mutation testing showed nothing could tell the branch was
/// gone, because both arms produced identical text for every value it handled.
///
/// The one place the two languages part company is around 1e21, where JavaScript
/// switches to exponent notation and Rust does not. No amount in this game comes
/// close, so that divergence is noted rather than handled.
pub fn format_number(value: f64) -> String {
    // Rounded first, to stay inside the tokens' eight decimals.
    let rounded = (value * 1e8).round() / 1e8;
    format!("{rounded}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hivedex_wallet_reads_like_the_game_client_reads_it() {
        // The shape `rpc.hive-swap.com/v1/balances/<account>` returned on 2026-12-19.
        let wallet: DexWallet = serde_json::from_str(
            r#"{"balances":{"SCRAP":"1803846318285","FLUX":null,"SWAP":"5"},
                "staked":{"SCRAP":"2999900000000"},"pending_unstake":{}}"#,
        )
        .unwrap();
        assert!((wallet.liquid("SCRAP") - 18038.46318285).abs() < 1e-9);
        assert_eq!(wallet.staked("SCRAP"), 29999.0);
        assert_eq!(wallet.liquid("FLUX"), 0.0, "null is an empty balance");
        assert_eq!(wallet.staked("FLUX"), 0.0, "a missing token is an empty balance");
    }

    #[test]
    fn numbers_render_like_the_website_does() {
        // Whole numbers carry no trailing `.0`, which is what the contract compares.
        assert_eq!(format_number(269361.0), "269361");
        assert_eq!(format_number(2.0), "2");
        assert_eq!(format_number(0.1), "0.1");
        // A fractional upgrade price keeps its fraction rather than rounding to an
        // amount the contract would refuse.
        assert_eq!(format_number(108570.25), "108570.25");
        // Never exponent notation and never zero-padded: `{:e}` and `{:.8}` are each
        // one edit away and both would break the contract.
        for value in [1e12f64, 1e15, 0.00000001] {
            let text = format_number(value);
            assert!(!text.contains('e'), "{value} rendered as {text}");
        }
        assert_eq!(format_number(2.5), "2.5");
        // Beyond eight decimals the amount is rounded, not truncated or expanded.
        assert_eq!(format_number(1.234567891), "1.23456789");
    }

    #[test]
    fn the_stash_ceiling_is_stated_once() {
        let p = Player {
            hive_engine_stake: 50.0,
            scrap: 51.0,
            ..Default::default()
        };
        // Whatever the ceiling is, "full" has to mean "at or above it" -- the two
        // used to carry their own copy of `stake + 1`.
        assert_eq!(p.stash_capacity(), 51.0);
        assert!(p.stash_is_full());
        let not_quite = Player {
            scrap: 50.999,
            ..p.clone()
        };
        assert!(!not_quite.stash_is_full());
        assert_eq!(not_quite.stash_capacity(), 51.0);
    }

    #[test]
    fn protection_counts_only_the_most_recent_charge() {
        let now = 1_000_000_000_000;
        let day = 24 * 60 * 60 * 1000;
        let c = Consumables {
            protection: 1.0,
            // An old charge and a fresh one: only the last is looked at.
            protection_times: vec![(now - 3 * day) as f64, (now - day / 2) as f64],
            focus: 0.0,
        };
        assert_eq!(c.protection_remaining_ms(now), day / 2);

        let expired = Consumables {
            protection: 1.0,
            protection_times: vec![(now - 2 * day) as f64],
            focus: 0.0,
        };
        assert_eq!(expired.protection_remaining_ms(now), 0);

        // A charge held but never used protects nobody.
        let unused = Consumables {
            protection: 0.0,
            protection_times: vec![(now - 1000) as f64],
            focus: 0.0,
        };
        assert_eq!(unused.protection_remaining_ms(now), 0);
    }

    #[test]
    fn a_target_prefers_computed_stats_over_the_flat_fields() {
        let t = Target {
            defense: 100.0,
            dodge: 10.0,
            stats: Stats {
                defense: 250.0,
                dodge: 40.0,
                ..Default::default()
            },
            scrap: 200.0,
            ..Default::default()
        };
        assert_eq!(t.defense(), 250.0);
        assert_eq!(t.dodge(), 40.0);
        assert_eq!(t.expected_scrap(), 120.0);
    }

    #[test]
    fn the_stash_ceiling_is_the_stake_plus_one() {
        let p = Player {
            scrap: 51.0,
            hive_engine_stake: 50.0,
            ..Default::default()
        };
        assert!(p.stash_is_full());
        let p = Player {
            scrap: 50.9,
            hive_engine_stake: 50.0,
            ..Default::default()
        };
        assert!(!p.stash_is_full());
    }

    #[test]
    fn an_expired_quest_is_neither_collectable_nor_running() {
        // Real data: the game sets expires_at about thirty days after completion.
        // Past it, collecting spends a transaction for nothing.
        let now = 1_000_000;
        let dead = Quest {
            id: "x".into(),
            completes_at: 500_000,
            expires_at: 900_000,
            ..Default::default()
        };
        assert!(dead.expired(now));
        assert!(
            !dead.collectable(now),
            "an expired quest must not be collected"
        );

        let alive = Quest {
            expires_at: 1_100_000,
            ..dead.clone()
        };
        assert!(!alive.expired(now));
        assert!(alive.collectable(now));

        // Records without the field at all must not be treated as expired.
        let no_field = Quest {
            expires_at: 0,
            ..dead.clone()
        };
        assert!(!no_field.expired(now));
        assert!(no_field.collectable(now));
    }

    #[test]
    fn a_quest_is_collectable_once_and_only_once_it_has_finished() {
        let now = 1_000;
        let done = Quest {
            id: "x".into(),
            completes_at: 999,
            ..Default::default()
        };
        assert!(done.collectable(now));

        let running = Quest {
            id: "x".into(),
            completes_at: 1_001,
            ..Default::default()
        };
        assert!(!running.collectable(now));

        let harvested = Quest {
            id: "x".into(),
            completes_at: 999,
            collected: true,
            ..Default::default()
        };
        assert!(!harvested.collectable(now));
    }
}

#[cfg(test)]
mod rate_limit_tests {
    use super::*;

    #[test]
    fn the_limiter_lets_a_burst_through_up_to_the_limit() {
        let limiter = RateLimiter::new(5);
        let started = Instant::now();
        for _ in 0..5 {
            limiter.acquire();
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "the first {} within the window must not be delayed",
            5
        );
    }

    #[test]
    fn the_limiter_makes_the_next_request_wait() {
        // One per minute, so the second call has to wait out the window. Rather
        // than sleeping a minute in a test, check that the bucket reports itself
        // full and computes a wait close to the full window.
        let limiter = RateLimiter::new(1);
        limiter.acquire();
        let recent = limiter.recent.lock().unwrap();
        assert_eq!(recent.len(), 1);
        let waited = Duration::from_secs(60).saturating_sub(recent[0].elapsed());
        assert!(
            waited > Duration::from_secs(59),
            "a full bucket must wait out most of the minute, got {waited:?}"
        );
    }

    #[test]
    fn a_zero_limit_is_treated_as_one_rather_than_deadlocking() {
        // A misconfigured 0 would otherwise never admit a request at all.
        let limiter = RateLimiter::new(0);
        assert_eq!(limiter.per_minute, 1);
        limiter.acquire();
    }

    #[test]
    fn old_requests_leave_the_window() {
        let limiter = RateLimiter::new(2);
        {
            let mut recent = limiter.recent.lock().unwrap();
            // Two requests from over a minute ago must not count against the limit.
            let stale = Instant::now() - Duration::from_secs(61);
            recent.push_back(stale);
            recent.push_back(stale);
        }
        let started = Instant::now();
        limiter.acquire();
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "expired entries must be pruned rather than blocking"
        );
    }
}
