mod autoplay;
mod calc_engine;
mod eta;
mod live_bridge;

use std::sync::{Arc, Mutex};

use bsc_rs::table_loader::{default_don_rules, load_reload_table_str};
use serde_json::Value;

use crate::controller::{AutoControl, BotController, BridgeControl};
use crate::picker::Picker;

fn picker() -> Picker {
    let table =
        load_reload_table_str(include_str!("../../tests/fixtures/reload-v4.json"), true).unwrap();
    Picker::with_rules(default_don_rules(), table, true, false)
}

#[derive(Default)]
struct TestLink(Mutex<Vec<Value>>);

impl BridgeControl for TestLink {
    fn drop_conn(&self) {}
}

impl AutoControl for TestLink {
    fn is_connected(&self) -> bool {
        true
    }

    fn send(&self, cmd: Value) -> bool {
        self.0.lock().unwrap().push(cmd);
        true
    }
}

fn controller() -> (BotController, Arc<TestLink>) {
    let link = Arc::new(TestLink::default());
    let ctl = BotController::new(None, Arc::new(picker()), link.clone(), link.clone());
    (ctl, link)
}
