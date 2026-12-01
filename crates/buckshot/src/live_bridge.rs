//! Pure state-transition tracking from Calc-Probe events (127.0.0.1:47600).

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub type PhoneBelief = Vec<BTreeMap<Option<u8>, f64>>;

pub const PROBE_PORT: u16 = 47600;
pub const HELLO_ACK_LINE: &[u8] = b"{\"v\":1,\"ev\":\"hello_ack\",\"ok\":true,\"known\":true}\n";

pub const UNKNOWN: u8 = 0;
pub const LIVE: u8 = 1;
pub const BLANK: u8 = 2;

/// Map game item name -> overlay slot index (`0..9`).
pub fn item_index(name: &str) -> Option<usize> {
    match name {
        "magnifying glass" => Some(0),
        "expired medicine" => Some(1),
        "burner phone" => Some(2),
        "handcuffs" => Some(3),
        "adrenaline" => Some(4),
        "handsaw" => Some(5),
        "cigarettes" => Some(6),
        "beer" => Some(7),
        "inverter" => Some(8),
        _ => None,
    }
}

/// Player items whose outcome arrives as a separate event: solving waits for it.
fn follow_event(item_name: &str) -> Option<&'static str> {
    match item_name {
        "adrenaline" => Some("item"),
        "beer" => Some("eject"),
        "magnifying glass" => Some("glass"),
        "burner phone" => Some("phone"),
        "expired medicine" => Some("medicine"),
        _ => None,
    }
}

/// Parse a `{"item_name": count, ...}` JSON object into the 9-slot overlay count array.
pub fn parse_items(val: Option<&Value>) -> [u32; 9] {
    let mut out = [0u32; 9];
    if let Some(map) = val.and_then(Value::as_object) {
        for (name, count) in map {
            if let Some(idx) = item_index(name) {
                if let Some(n) = json_as_i64(count) {
                    out[idx] = n.max(0) as u32;
                }
            }
        }
    }
    out
}

/// Parse an item-order JSON array, keeping only recognized game item names.
pub fn parse_item_order(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|n| item_index(n).is_some())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_shell(s: Option<&str>) -> Option<u8> {
    match s {
        Some("live") => Some(LIVE),
        Some("blank") => Some(BLANK),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turn {
    Player,
    Dealer,
}

impl Turn {
    pub fn from_str(s: &str) -> Option<Self> {
        match s {
            "player" => Some(Turn::Player),
            "dealer" => Some(Turn::Dealer),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LastPop {
    Shot,
    Eject,
}

/// Live game state tracked exclusively by `apply_event`.
#[derive(Clone, Debug)]
pub struct GameTracker {
    pub max_hp_round: i32,
    pub dealer_prev_cigs: Option<i32>,
    pub player_hp: i32,
    pub enemy_hp: i32,
    pub player_items: [u32; 9],
    pub enemy_items: [u32; 9],
    pub player_order: Option<Vec<String>>,
    pub enemy_order: Option<Vec<String>>,
    pub live_shells: i32,
    pub blank_shells: i32,
    /// `0` = unknown, `1` = LIVE, `2` = BLANK.
    pub shell_sequence: Vec<u8>,
    /// `0` = free, `1` = cuffed, `2` = cooldown (CUFF_SPENT).
    pub cuff_state: i32,
    pub saw_active: bool,
    pub front_inverted: bool,
    pub turn: Option<Turn>,
    pub fired: i32,
    /// `(fired_at_use, shells_at_use)` per dealer burner phone use.
    pub dealer_phones: Vec<(i32, usize)>,
    pub load_id: u64,
    pub in_run: bool,
    pub loaded: bool,
    pub round_over: bool,
    pub desync: bool,
    pub link_mode: Option<String>,
    pub stealing_since: Option<f64>,
    pub awaiting_ev: Option<&'static str>,
    pub turn_check: bool,
    pub dealer_seen: bool,
    pub rounds_won: u64,
    pub last_pop: Option<LastPop>,
    pub last_seq: Option<i64>,
}

/// Comparable snapshot of solver-relevant tracker fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SolverInputsKey {
    pub player_hp: i32,
    pub enemy_hp: i32,
    pub player_items: [u32; 9],
    pub enemy_items: [u32; 9],
    pub player_order: Vec<String>,
    pub enemy_order: Vec<String>,
    pub shell_sequence: Vec<u8>,
    pub live_shells: i32,
    pub blank_shells: i32,
    pub max_hp_round: i32,
    pub cuff_state: i32,
    pub saw_active: bool,
    pub front_inverted: bool,
    pub turn: Option<Turn>,
    pub round_over: bool,
    pub desync: bool,
    pub awaiting_ev: Option<&'static str>,
    pub fired: i32,
    pub dealer_phones: Vec<(i32, usize)>,
    pub dealer_prev_cigs: Option<i32>,
}

impl Default for GameTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl GameTracker {
    pub fn new() -> Self {
        GameTracker {
            max_hp_round: 4,
            dealer_prev_cigs: None,
            player_hp: 4,
            enemy_hp: 4,
            player_items: [0; 9],
            enemy_items: [0; 9],
            player_order: None,
            enemy_order: None,
            live_shells: 0,
            blank_shells: 0,
            shell_sequence: Vec::new(),
            cuff_state: 0,
            saw_active: false,
            front_inverted: false,
            turn: Some(Turn::Player),
            fired: 0,
            dealer_phones: Vec::new(),
            load_id: 0,
            in_run: false,
            loaded: false,
            round_over: false,
            desync: false,
            link_mode: None,
            stealing_since: None,
            awaiting_ev: None,
            turn_check: false,
            dealer_seen: false,
            rounds_won: 0,
            last_pop: None,
            last_seq: None,
        }
    }

    pub fn solver_inputs_key(&self) -> SolverInputsKey {
        SolverInputsKey {
            player_hp: self.player_hp,
            enemy_hp: self.enemy_hp,
            player_items: self.player_items,
            enemy_items: self.enemy_items,
            player_order: self.player_order.clone().unwrap_or_default(),
            enemy_order: self.enemy_order.clone().unwrap_or_default(),
            shell_sequence: self.shell_sequence.clone(),
            live_shells: self.live_shells,
            blank_shells: self.blank_shells,
            max_hp_round: self.max_hp_round,
            cuff_state: self.cuff_state,
            saw_active: self.saw_active,
            front_inverted: self.front_inverted,
            turn: self.turn,
            round_over: self.round_over,
            desync: self.desync,
            awaiting_ev: self.awaiting_ev,
            fired: self.fired,
            dealer_phones: self.dealer_phones.clone(),
            dealer_prev_cigs: self.dealer_prev_cigs,
        }
    }

    /// True while waiting for a player item's follow-up event (adrenaline steal,
    /// beer eject, glass/phone reveal, medicine outcome).
    pub fn in_steal_step(&self, now: f64) -> bool {
        match self.stealing_since {
            Some(t) => now - t < 8.0,
            None => false,
        }
    }

    pub fn can_solve(&self, now: f64) -> bool {
        self.turn == Some(Turn::Player)
            && !self.round_over
            && !self.desync
            && !self.in_steal_step(now)
            && !self.shell_sequence.is_empty()
            && self.player_hp > 0
            && self.enemy_hp > 0
    }

    /// Per dealer phone use: `{current slot index: probability}` for the shell he
    /// learned, with `None` for knowledge already used up (that shell left the gun).
    pub fn dealer_phone_belief(&self) -> PhoneBelief {
        let mut out = Vec::with_capacity(self.dealer_phones.len());
        for &(f, n) in &self.dealer_phones {
            if n < 2 {
                continue;
            }
            let mut dist: BTreeMap<Option<u8>, f64> = BTreeMap::new();
            let p_each = 1.0 / ((n - 1) as f64);
            for idx in 1..n {
                let rel = f + (idx as i32) - self.fired;
                let key = if rel >= 0 { Some(rel as u8) } else { None };
                *dist.entry(key).or_insert(0.0) += p_each;
            }
            out.push(dist);
        }
        out
    }

    fn apply_hp(&mut self, m: &Value) {
        if let Some(hp) = m.get("hp").and_then(Value::as_array) {
            if let (Some(p), Some(d)) = (
                hp.first().and_then(json_as_i64),
                hp.get(1).and_then(json_as_i64),
            ) {
                self.player_hp = p as i32;
                self.enemy_hp = d as i32;
            }
        }
    }

    fn apply_orders(&mut self, items: Option<&Value>) {
        if let Some(order) = items.and_then(|v| v.get("order")).and_then(Value::as_object) {
            self.player_order = Some(parse_item_order(order.get("player")));
            self.enemy_order = Some(parse_item_order(order.get("dealer")));
        }
    }

    fn add_hp(&mut self, side: &str, delta: i32) {
        if side == "player" {
            self.player_hp = (self.player_hp + delta).clamp(0, self.max_hp_round);
        } else {
            self.enemy_hp = (self.enemy_hp + delta).clamp(0, self.max_hp_round);
        }
    }

    fn adj_shell(&mut self, live: bool, delta: i32) {
        if live {
            self.live_shells = (self.live_shells + delta).max(0);
        } else {
            self.blank_shells = (self.blank_shells + delta).max(0);
        }
    }

    fn swap_shell(&mut self, to_live: bool) {
        self.adj_shell(!to_live, -1);
        self.adj_shell(to_live, 1);
    }

    fn consume_front_seen(&mut self, shell: Option<&str>) {
        let live = match shell {
            Some("live") => true,
            Some("blank") => false,
            _ => self.live_shells >= self.blank_shells,
        };
        self.adj_shell(if self.front_inverted { !live } else { live }, -1);
        if !self.shell_sequence.is_empty() {
            self.shell_sequence.remove(0);
            self.fired += 1;
        }
        self.front_inverted = false;
    }

    fn on_inverter(&mut self, by_dealer: bool) -> Option<String> {
        if self.shell_sequence.is_empty() {
            return None;
        }
        if by_dealer {
            if self.front_inverted {
                self.front_inverted = false;
            } else if self.shell_sequence[0] == LIVE {
                self.swap_shell(false);
                self.shell_sequence[0] = BLANK;
                return None;
            } else {
                self.swap_shell(true);
            }
            self.shell_sequence[0] = LIVE;
            return Some("Dealer inverted: current shell is LIVE".to_string());
        }
        if self.shell_sequence[0] == LIVE || self.shell_sequence[0] == BLANK {
            let was_live = self.shell_sequence[0] == LIVE;
            self.swap_shell(!was_live);
            self.shell_sequence[0] = if was_live { BLANK } else { LIVE };
            return Some(format!(
                "Inverted: current shell is now {}",
                if was_live { "BLANK" } else { "LIVE" }
            ));
        }
        self.front_inverted = !self.front_inverted;
        if self.front_inverted {
            Some("Inverted unknown shell".to_string())
        } else {
            None
        }
    }

    fn check_seq(&mut self, ev: &str, m: &Value) -> bool {
        let seq = m.get("seq").and_then(json_as_i64);
        if ev == "hello" || seq.is_none() {
            self.last_seq = seq;
            return false;
        }
        let last = self.last_seq;
        self.last_seq = seq;
        let gap = match (last, seq) {
            (Some(l), Some(s)) => s > l + 1,
            _ => false,
        };
        gap || ev == "gap"
    }
}

fn other_side(side: &str) -> &'static str {
    if side == "player" {
        "dealer"
    } else {
        "player"
    }
}

fn drop_first(seq: &mut Option<Vec<String>>, name: &str) {
    if let Some(list) = seq.as_mut() {
        if let Some(pos) = list.iter().position(|x| x == name) {
            list.remove(pos);
        }
    }
}

pub fn json_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

pub fn json_as_i64(val: &Value) -> Option<i64> {
    match val {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::Bool(b) => Some(if *b { 1 } else { 0 }),
        _ => None,
    }
}

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Apply one Calc-Probe JSON event to `o`, using wall-clock time for follow-up holds.
pub fn apply_event(o: &mut GameTracker, m: &Value) -> Result<Option<String>, String> {
    apply_event_at(o, m, now_unix_secs())
}

/// Pure state transition with explicit timestamp `now_secs`.
pub fn apply_event_at(
    o: &mut GameTracker,
    m: &Value,
    now_secs: f64,
) -> Result<Option<String>, String> {
    let ev = m.get("ev").and_then(Value::as_str).unwrap_or("");
    if o.check_seq(ev, m) && ev != "load" {
        o.desync = true;
    }

    let actor = m.get("actor").and_then(Value::as_str);
    if actor == Some("player") && matches!(ev, "item" | "shot" | "eject") {
        o.turn = Some(Turn::Player);
    } else if actor == Some("dealer")
        || (ev == "turn"
            && m.get("who").and_then(Value::as_str) == Some("dealer")
            && !json_truthy(m.get("cuffed_skip")))
    {
        o.dealer_seen = true;
    }

    if matches!(ev, "turn" | "shot" | "load" | "end")
        || o.awaiting_ev.is_some_and(|await_ev| await_ev == ev)
    {
        o.stealing_since = None;
        o.awaiting_ev = None;
    }

    if ev == "hello" {
        let mode = m.get("mode").and_then(Value::as_str).map(str::to_string);
        o.link_mode = mode.clone();
        o.in_run = true;
        o.shell_sequence.clear();
        o.live_shells = 0;
        o.blank_shells = 0;
        o.front_inverted = false;
        o.fired = 0;
        o.dealer_phones.clear();
        o.loaded = false;
        o.desync = false;
        if mode.as_deref() != Some("endless") {
            return Ok(Some(
                "Live link: not Double or Nothing - tracking off".to_string(),
            ));
        }
        return Ok(Some("Live link connected".to_string()));
    }

    if let Some(ref mode) = o.link_mode {
        if mode != "endless" {
            return Ok(None);
        }
    }

    match ev {
        "load" => {
            let live = m
                .get("live")
                .and_then(json_as_i64)
                .ok_or_else(|| "load event missing 'live'".to_string())? as i32;
            let blank = m
                .get("blank")
                .and_then(json_as_i64)
                .ok_or_else(|| "load event missing 'blank'".to_string())? as i32;
            if let Some(mh) = m.get("max_hp").and_then(json_as_i64) {
                o.max_hp_round = mh as i32;
            }
            o.apply_hp(m);
            let items = m.get("items");
            o.player_items = parse_items(items.and_then(|v| v.get("player")));
            o.enemy_items = parse_items(items.and_then(|v| v.get("dealer")));
            o.player_order = None;
            o.enemy_order = None;
            o.apply_orders(items);

            o.live_shells = live;
            o.blank_shells = blank;
            o.shell_sequence = vec![UNKNOWN; (live + blank).max(0) as usize];
            o.cuff_state = m
                .get("dealer_cuff")
                .and_then(json_as_i64)
                .unwrap_or(0) as i32;
            o.dealer_prev_cigs = m.get("prev_cigs").and_then(json_as_i64).map(|v| v as i32);

            let has_sawed_key = m.as_object().is_some_and(|obj| obj.contains_key("sawed"));
            o.saw_active = if has_sawed_key {
                json_truthy(m.get("sawed"))
            } else {
                m.get("kind").and_then(Value::as_str) == Some("reload")
                    && o.saw_active
                    && o.last_pop == Some(LastPop::Eject)
            };
            o.last_pop = None;
            o.front_inverted = false;
            let first_turn = m
                .get("first_turn")
                .and_then(Value::as_str)
                .unwrap_or("player");
            o.turn = Turn::from_str(first_turn);
            o.turn_check = m.get("kind").and_then(Value::as_str) == Some("resync")
                && o.turn == Some(Turn::Dealer);
            o.dealer_seen = false;
            o.fired = 0;
            o.dealer_phones.clear();
            o.load_id += 1;
            o.in_run = true;
            o.loaded = true;
            o.round_over = false;
            o.desync = false;
            Ok(Some(format!("New load: {live} live / {blank} blank")))
        }
        "sync" => {
            o.apply_hp(m);
            if let Some(mh) = m.get("max_hp").and_then(json_as_i64) {
                if mh != 0 {
                    o.max_hp_round = mh as i32;
                }
            }
            if let Some(items_val) = m.get("items") {
                if json_truthy(Some(items_val)) {
                    o.player_items = parse_items(items_val.get("player"));
                    o.enemy_items = parse_items(items_val.get("dealer"));
                    o.apply_orders(Some(items_val));
                }
            }
            if let Some(obj) = m.as_object() {
                if obj.contains_key("sawed") {
                    o.saw_active = json_truthy(obj.get("sawed"));
                }
                if let Some(dc) = obj.get("dealer_cuff").and_then(json_as_i64) {
                    o.cuff_state = dc as i32;
                }
                if let Some(pc) = obj.get("prev_cigs").and_then(json_as_i64) {
                    o.dealer_prev_cigs = Some(pc as i32);
                }
            }
            if let Some(left) = m.get("left").and_then(json_as_i64) {
                if left as usize != o.shell_sequence.len() {
                    o.desync = true;
                    return Ok(Some(format!(
                        "Out of sync: game has {left} shells, overlay {}",
                        o.shell_sequence.len()
                    )));
                }
            }
            Ok(None)
        }
        "turn" => {
            let who = m.get("who").and_then(Value::as_str);
            let skip = json_truthy(m.get("cuffed_skip"));
            if who == Some("dealer") {
                if skip && o.cuff_state == 1 {
                    o.cuff_state = 2;
                } else if !skip {
                    o.cuff_state = 0;
                }
            }
            o.turn = if skip {
                None
            } else {
                who.and_then(Turn::from_str)
            };
            if who == Some("player") && skip {
                return Ok(Some("You're cuffed - turn skipped".to_string()));
            }
            Ok(None)
        }
        "shot" => {
            let shell = m.get("shell").and_then(Value::as_str);
            let actor = actor.unwrap_or("player");
            let victim = if m.get("target").and_then(Value::as_str) == Some("self") {
                actor
            } else {
                other_side(actor)
            };
            o.consume_front_seen(shell);
            if shell == Some("live") {
                let dmg = m.get("damage").and_then(json_as_i64).unwrap_or(1) as i32;
                o.add_hp(victim, -dmg);
            }
            o.saw_active = false;
            o.last_pop = Some(LastPop::Shot);
            o.turn = None;
            Ok(None)
        }
        "eject" => {
            o.last_pop = Some(LastPop::Eject);
            o.consume_front_seen(m.get("shell").and_then(Value::as_str));
            Ok(None)
        }
        "glass" => {
            if let Some(new_v) = parse_shell(m.get("shell").and_then(Value::as_str)) {
                if let Some(front) = o.shell_sequence.first_mut() {
                    if *front != new_v {
                        *front = new_v;
                        if o.front_inverted {
                            o.swap_shell(new_v == LIVE);
                            o.front_inverted = false;
                        }
                    }
                }
            }
            Ok(None)
        }
        "phone" => {
            if let (Some(s), Some(v)) = (
                m.get("slot").and_then(json_as_i64),
                parse_shell(m.get("shell").and_then(Value::as_str)),
            ) {
                if s > 0 && (s as usize) < o.shell_sequence.len() {
                    o.shell_sequence[s as usize] = v;
                }
            }
            Ok(None)
        }
        "item" => {
            let actor = actor.unwrap_or("player");
            let name = m.get("item").and_then(Value::as_str);
            let stolen = json_truthy(m.get("stolen"));
            let follow = name.and_then(follow_event);
            if actor == "player" && follow.is_some() && !(stolen && follow == Some("item")) {
                o.stealing_since = Some(now_secs);
                o.awaiting_ev = follow;
            } else if stolen {
                o.stealing_since = None;
                o.awaiting_ev = None;
            }
            let owner = if stolen { other_side(actor) } else { actor };
            if let Some(item_name) = name {
                if let Some(idx) = item_index(item_name) {
                    if owner == "player" {
                        o.player_items[idx] = o.player_items[idx].saturating_sub(1);
                        drop_first(&mut o.player_order, item_name);
                    } else {
                        o.enemy_items[idx] = o.enemy_items[idx].saturating_sub(1);
                        drop_first(&mut o.enemy_order, item_name);
                    }
                }
                if item_name == "burner phone" && actor == "dealer" {
                    let n = o.shell_sequence.len();
                    if n >= 2 {
                        o.dealer_phones.push((o.fired, n));
                    }
                }
                if item_name == "inverter" {
                    return Ok(o.on_inverter(actor == "dealer"));
                }
                if item_name == "handsaw" {
                    o.saw_active = true;
                } else if item_name == "handcuffs" && actor == "player" {
                    o.cuff_state = 1;
                } else if item_name == "cigarettes" {
                    o.add_hp(actor, 1);
                }
            }
            Ok(None)
        }
        "medicine" => {
            let actor = actor.unwrap_or("player");
            let healed = json_truthy(m.get("healed"));
            o.add_hp(actor, if healed { 2 } else { -1 });
            Ok(None)
        }
        "end" => {
            o.round_over = true;
            if m.get("who").and_then(Value::as_str) == Some("dealer") {
                o.rounds_won += 1;
                Ok(Some("Round over - you won".to_string()))
            } else {
                o.rounds_won = 0;
                o.in_run = false;
                Ok(Some("Round over - dealer won".to_string()))
            }
        }
        _ => Ok(None),
    }
}
