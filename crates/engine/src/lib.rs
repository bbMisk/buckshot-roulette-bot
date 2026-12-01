//! Buckshot Roulette exact expectimax solver library (v5).
//!
//! Pure Rust library by default; enable the `python` feature to build the
//! PyO3 `bsc_rs` Python extension module (`RustSolver` and `ReloadBatch`).

pub mod actions;
pub mod dealer;
pub mod memo_key;
pub mod reload_model;
pub mod rules;
pub mod solver;
pub mod state;
pub mod table_loader;

#[cfg(feature = "python")]
mod py_ext {
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::Mutex;

    use pyo3::exceptions::{PyKeyError, PyRuntimeError, PyValueError};
    use pyo3::prelude::*;

    use crate::memo_key::validate_bounds;
    use crate::reload_model::{
        BatchStartEntry, CarryWinModel, KeyRackModel, RackReloadTable, TopupConfig, NUM_DON_ITEMS,
    };
    use crate::rules::{DealerRules, ItemRules, Rules};
    use crate::solver::{
        build_reload_table, build_schedule, eval_reload_sweep, EvalAbort, EvalHooks, EvalResult,
        SolverCore, SweepAbort, WorkerScratch,
    };
    use crate::state::{
        normalize_particles_u64, ChamberState, GameState, Item, ItemRack, Player, DEALER_TARGET_NONE,
        MAX_CHAMBER_LEN, NUM_ITEMS,
    };

    type PyChildTuple = (u8, Option<u8>, Option<u8>, f64, bool);
    type PyEvalTuple = (f64, Vec<PyChildTuple>, u64);
    type PyReloadStateTuple = (u8, u8, u8, bool, u8, u8, Vec<u8>, Vec<u8>, u8);
    type PyTopupTuple = (u8, u8, u8, bool, u16, Vec<u8>, Vec<f64>);
    type PyBatchStartTuple = (u8, PyTopupTuple, f64, Vec<f64>, Vec<f64>, f64);

    // ---------------------------------------------------------------------------
    // Rules & reload-table extraction from Python objects
    // ---------------------------------------------------------------------------

    macro_rules! attr {
        ($obj:expr, $name:literal, $ty:ty) => {
            $obj.getattr($name)?.extract::<$ty>()?
        };
    }

    const ITEM_ATTRS: [&str; NUM_ITEMS] = [
        "cigarettes",
        "handcuffs",
        "beer",
        "handsaw",
        "magnifying_glass",
        "adrenaline",
        "expired_medicine",
        "burner_phone",
        "inverter",
        "remote",
    ];

    fn parse_rules(rules_obj: &Bound<'_, PyAny>) -> PyResult<Rules> {
        let turns = rules_obj.getattr("turns")?;
        let sem = rules_obj.getattr("item_semantics")?;
        let d = rules_obj.getattr("dealer")?;

        let cigs = sem.getattr("cigarettes")?;
        let beer = sem.getattr("beer")?;
        let saw = sem.getattr("handsaw")?;
        let adren = sem.getattr("adrenaline")?;
        let med = sem.getattr("expired_medicine")?;
        let phone = sem.getattr("burner_phone")?;

        let mut retains_turn = [true; NUM_ITEMS];
        let mut all_retain_turn = true;
        for (i, name) in ITEM_ATTRS.iter().enumerate() {
            let rt = sem.getattr(*name)?.getattr("retains_turn")?.extract::<bool>()?;
            retains_turn[i] = rt;
            if !rt {
                all_retain_turn = false;
            }
        }

        Ok(Rules {
            is_endless: attr!(rules_obj, "is_endless", bool),
            base_damage: attr!(turns, "base_damage", u8),
            items: ItemRules {
                cigarettes_heal: attr!(cigs, "heal", u8),
                beer_clears_sawed: attr!(beer, "clears_sawed", bool),
                handsaw_damage: attr!(saw, "damage", u8),
                adrenaline_usable_with_nothing_to_steal: attr!(
                    adren,
                    "usable_with_nothing_to_steal",
                    bool
                ),
                expired_medicine_heal: attr!(med, "heal", u8),
                expired_medicine_harm: attr!(med, "harm", u8),
                expired_medicine_heal_probability: attr!(med, "heal_probability", f64),
                burner_phone_player_index_decrement_from: attr!(
                    phone,
                    "player_index_decrement_from",
                    i32
                ),
                burner_phone_dealer_index_decrement_at: attr!(
                    phone,
                    "dealer_index_decrement_at",
                    i32
                ),
                retains_turn,
                all_retain_turn,
            },
            dealer: DealerRules {
                knows_shell_after_own_magnifying_glass: attr!(
                    d,
                    "knows_shell_after_own_magnifying_glass",
                    bool
                ),
                knows_shell_when_one_remains: attr!(d, "knows_shell_when_one_remains", bool),
                unknown_shell_more_live_shoots_player: attr!(
                    d,
                    "unknown_shell_more_live_shoots_player",
                    bool
                ),
                unknown_shell_more_blank_shoots_self: attr!(
                    d,
                    "unknown_shell_more_blank_shoots_self",
                    bool
                ),
                unknown_shell_equal_coinflip: attr!(d, "unknown_shell_equal_coinflip", f64),
                always_uses_handcuffs: attr!(d, "always_uses_handcuffs", bool),
                handcuffs_requires_min_shells_remaining: attr!(
                    d,
                    "handcuffs_requires_min_shells_remaining",
                    u8
                ),
                uses_cigarettes_below_max_hp: attr!(d, "uses_cigarettes_below_max_hp", bool),
                medicine_requires_below_max_hp: attr!(d, "medicine_requires_below_max_hp", bool),
                medicine_requires_hp_at_least: attr!(d, "medicine_requires_hp_at_least", u8),
                medicine_requires_no_cigarettes_held: attr!(
                    d,
                    "medicine_requires_no_cigarettes_held",
                    bool
                ),
                medicine_once_per_turn: attr!(d, "medicine_once_per_turn", bool),
                medicine_checks_previous_scan_cigs: attr!(
                    d,
                    "medicine_checks_previous_scan_cigs",
                    bool
                ),
                uses_handsaw_only_when_shooting_player: attr!(
                    d,
                    "uses_handsaw_only_when_shooting_player",
                    bool
                ),
                uses_beer_when_knows_blank_or_not_knows_live: attr!(
                    d,
                    "uses_beer_when_knows_blank_or_not_knows_live",
                    bool
                ),
                beer_requires_min_shells_remaining: attr!(d, "beer_requires_min_shells_remaining", u8),
                beer_keeps_known_blank_target: attr!(d, "beer_keeps_known_blank_target", bool),
                uses_inverter_only_when_knows_blank: attr!(
                    d,
                    "uses_inverter_only_when_knows_blank",
                    bool
                ),
                uses_glass_when_chambered_shell_unknown: attr!(
                    d,
                    "uses_glass_when_chambered_shell_unknown",
                    bool
                ),
                glass_requires_min_shells_remaining: attr!(
                    d,
                    "glass_requires_min_shells_remaining",
                    u8
                ),
                burner_phone_min_shells_remaining: attr!(d, "burner_phone_min_shells_remaining", u8),
            },
        })
    }

    fn parse_topup(topup_opt: Option<PyTopupTuple>) -> PyResult<TopupConfig> {
        let Some((max_slots, dealt_min, dealt_max, shared_deal_count, item_mask, caps_vec, cfg_weights)) =
            topup_opt
        else {
            return Ok(TopupConfig::default());
        };
        if caps_vec.len() < NUM_DON_ITEMS {
            return Err(PyValueError::new_err(format!(
                "topup.caps must have length >= {}, got {}",
                NUM_DON_ITEMS,
                caps_vec.len()
            )));
        }
        let mut caps = [0u8; NUM_DON_ITEMS];
        caps.copy_from_slice(&caps_vec[..NUM_DON_ITEMS]);
        Ok(TopupConfig {
            max_slots,
            dealt_min,
            dealt_max,
            shared_deal_count,
            item_mask,
            caps,
            cfg_weights,
        })
    }

    /// Accept either v4 8-tuples `(hp_p, hp_d, max_hp, sawed, base, theta, cfg_bias, anchor)`
    /// or legacy v3 5-tuples `(hp_p, hp_d, max_hp, sawed, val)`.
    fn parse_reload_table(
        reload_entries: &Bound<'_, PyAny>,
        topup_opt: Option<PyTopupTuple>,
        use_carried_racks: bool,
    ) -> PyResult<RackReloadTable> {
        let topup = parse_topup(topup_opt)?;
        let mut parsed: Vec<(u8, u8, u8, bool, KeyRackModel)> = Vec::new();
        for item in reload_entries.try_iter()? {
            let obj = item?;
            let len = obj.len()?;
            if len == 5 {
                let (hp_p, hp_d, max_hp, sawed, val): (u8, u8, u8, bool, f64) = obj.extract()?;
                parsed.push((hp_p, hp_d, max_hp, sawed, KeyRackModel::constant(val)));
            } else if len == 8 {
                let (hp_p, hp_d, max_hp, sawed, base, theta, cfg_bias, anchor): (
                    u8,
                    u8,
                    u8,
                    bool,
                    f64,
                    Vec<f64>,
                    Vec<f64>,
                    f64,
                ) = obj.extract()?;
                if !theta.is_empty() && cfg_bias.len() != topup.cfg_weights.len() {
                    return Err(PyValueError::new_err(format!(
                        "reload entry cfg_bias length {} != topup.cfg_weights length {}",
                        cfg_bias.len(),
                        topup.cfg_weights.len()
                    )));
                }
                let km = KeyRackModel::from_parts(base, &theta, cfg_bias, anchor)
                    .map_err(PyValueError::new_err)?;
                parsed.push((hp_p, hp_d, max_hp, sawed, km));
            } else {
                return Err(PyValueError::new_err(format!(
                    "reload_entries: expected 5-tuple or 8-tuple, got length {len}"
                )));
            }
        }
        Ok(build_reload_table(topup, use_carried_racks, parsed))
    }

    fn parse_optional_reload_table(
        reload_entries: Option<&Bound<'_, PyAny>>,
        topup_opt: Option<PyTopupTuple>,
        use_carried_racks: bool,
    ) -> PyResult<RackReloadTable> {
        if let Some(entries) = reload_entries {
            parse_reload_table(entries, topup_opt, use_carried_racks)
        } else {
            Ok(RackReloadTable::new(
                parse_topup(topup_opt)?,
                use_carried_racks,
            ))
        }
    }

    fn parse_carry_win_model(
        carry_win_entries: Option<&Bound<'_, PyAny>>,
        use_carried_racks: bool,
    ) -> PyResult<CarryWinModel> {
        let Some(entries_obj) = carry_win_entries else {
            return Ok(CarryWinModel::default());
        };
        let mut parsed: Vec<BatchStartEntry> = Vec::new();
        for item in entries_obj.try_iter()? {
            let obj = item?;
            let (_max_hp, topup_tuple, base, theta, cfg_bias, anchor): PyBatchStartTuple =
                obj.extract()?;
            let topup = parse_topup(Some(topup_tuple))?;
            if !theta.is_empty() && cfg_bias.len() != topup.cfg_weights.len() {
                return Err(PyValueError::new_err(format!(
                    "carry_win entry cfg_bias length {} != topup.cfg_weights length {}",
                    cfg_bias.len(),
                    topup.cfg_weights.len()
                )));
            }
            let model = KeyRackModel::from_parts(base, &theta, cfg_bias, anchor)
                .map_err(PyValueError::new_err)?;
            parsed.push(BatchStartEntry { topup, model });
        }
        Ok(CarryWinModel::new(parsed, use_carried_racks))
    }

    fn rack_to_vec(rack: ItemRack) -> Vec<u8> {
        let mut out = Vec::with_capacity(rack.len());
        let mut x = rack.0;
        while x != 0 {
            out.push(((x & 0xF) as u8) - 1);
            x >>= 4;
        }
        out
    }

    // ---------------------------------------------------------------------------
    // Python callback hooks (monomorphized on `HAS_CANCEL` to eliminate branch)
    // ---------------------------------------------------------------------------

    struct PyHooks<const HAS_CANCEL: bool> {
        cancel_fn: Option<Py<PyAny>>,
        progress_fn: Option<Py<PyAny>>,
        reload_fn: Option<Py<PyAny>>,
        reload_fn_takes_racks: bool,
        carry_win_fn: Option<Py<PyAny>>,
    }

    impl<const HAS_CANCEL: bool> EvalHooks for PyHooks<HAS_CANCEL> {
        type Error = PyErr;
        const HAS_CANCEL: bool = HAS_CANCEL;

        fn check_cancelled(&mut self) -> Result<bool, PyErr> {
            let Some(ref cb) = self.cancel_fn else {
                return Ok(false);
            };
            Python::attach(|py| cb.bind(py).call0()?.is_truthy())
        }

        fn report_progress(&mut self, done: usize, total: usize, nodes: u64) -> Result<(), PyErr> {
            let Some(ref cb) = self.progress_fn else {
                return Ok(());
            };
            Python::attach(|py| {
                cb.bind(py).call1((done, total, nodes))?;
                Ok(())
            })
        }

        fn fetch_reload(
            &mut self,
            hp_p: u8,
            hp_d: u8,
            max_hp: u8,
            sawed: bool,
            p_rack: ItemRack,
            d_rack: ItemRack,
        ) -> Result<f64, PyErr> {
            let Some(ref cb) = self.reload_fn else {
                return Err(PyKeyError::new_err(format!(
                    "reload_value: ({hp_p}, {hp_d}, {max_hp}, {sawed}) is outside the reload table"
                )));
            };
            let takes_racks = self.reload_fn_takes_racks;
            Python::attach(|py| {
                if takes_racks {
                    cb.bind(py)
                        .call1((
                            hp_p,
                            hp_d,
                            max_hp,
                            sawed,
                            rack_to_vec(p_rack),
                            rack_to_vec(d_rack),
                        ))?
                        .extract::<f64>()
                } else {
                    cb.bind(py)
                        .call1((hp_p, hp_d, max_hp, sawed))?
                        .extract::<f64>()
                }
            })
        }

        fn fetch_carry_win(&mut self, p_rack: ItemRack, d_rack: ItemRack) -> Result<f64, PyErr> {
            let Some(ref cb) = self.carry_win_fn else {
                return Err(PyKeyError::new_err(
                    "carry_win_value: carry_win model is missing and no callback was provided",
                ));
            };
            Python::attach(|py| {
                cb.bind(py)
                    .call1((rack_to_vec(p_rack), rack_to_vec(d_rack)))?
                    .extract::<f64>()
            })
        }
    }

    // ---------------------------------------------------------------------------
    // RustSolver PyClass
    // ---------------------------------------------------------------------------

    #[pyclass(frozen)]
    pub struct RustSolver {
        rules: Rules,
        inner: Mutex<SolverCore>,
    }

    #[pymethods]
    impl RustSolver {
        #[new]
        #[pyo3(signature = (rules, reload_entries, topup=None, use_carried_racks=true, carry_reload_entries=None, carry_win_entries=None))]
        fn new(
            rules: &Bound<'_, PyAny>,
            reload_entries: &Bound<'_, PyAny>,
            topup: Option<PyTopupTuple>,
            use_carried_racks: bool,
            carry_reload_entries: Option<&Bound<'_, PyAny>>,
            carry_win_entries: Option<&Bound<'_, PyAny>>,
        ) -> PyResult<Self> {
            let parsed = parse_rules(rules)?;
            let table = parse_reload_table(reload_entries, topup.clone(), use_carried_racks)?;
            let carry_reload_table =
                parse_optional_reload_table(carry_reload_entries, topup, use_carried_racks)?;
            let carry_win_model = parse_carry_win_model(carry_win_entries, use_carried_racks)?;
            Ok(RustSolver {
                rules: parsed,
                inner: Mutex::new(SolverCore::new(table, carry_reload_table, carry_win_model)),
            })
        }

        /// Evaluate a `GameState`. Returns `None` if cancelled via `cancel_fn`,
        /// otherwise `(value, children, nodes)` where each child is
        /// `(action_kind, item_code, steal_code, value, wasted)`.
        #[pyo3(signature = (chamber, hp, items, flags, belief=None, cancel_fn=None, progress_fn=None, reload_fn=None, reload_fn_takes_racks=false, carry_win=false, carry_win_fn=None))]
        fn evaluate(
            &self,
            py: Python<'_>,
            chamber: (Vec<i8>, u8, u8, bool),
            hp: (i32, i32, u8),
            items: (Vec<u8>, Vec<u8>),
            flags: (bool, u8, u8, u8, u32, bool, u8, u8),
            belief: Option<(u8, Vec<(u32, u64)>)>,
            cancel_fn: Option<Py<PyAny>>,
            progress_fn: Option<Py<PyAny>>,
            reload_fn: Option<Py<PyAny>>,
            reload_fn_takes_racks: bool,
            carry_win: bool,
            carry_win_fn: Option<Py<PyAny>>,
        ) -> PyResult<Option<PyEvalTuple>> {
            let (hp_p_raw, hp_d_raw, max_hp) = hp;
            let hp_p = hp_p_raw.max(0);
            let hp_d = hp_d_raw.max(0);
            if hp_p > 255 || hp_d > 255 {
                return Err(PyValueError::new_err(format!(
                    "HP out of range: ({hp_p}, {hp_d})"
                )));
            }

            let (items_p_vec, items_d_vec) = items;
            let rack_p = ItemRack::from_raw(&items_p_vec).map_err(PyValueError::new_err)?;
            let rack_d = ItemRack::from_raw(&items_d_vec).map_err(PyValueError::new_err)?;

            let (
                sawed,
                cuffed_p,
                cuffed_d,
                turn_raw,
                dealer_knows_raw,
                dealer_used_medicine,
                dealer_target,
                dealer_prev_cigs,
            ) = flags;
            let turn = Player::from_u8(turn_raw)
                .ok_or_else(|| PyValueError::new_err(format!("invalid turn value: {turn_raw}")))?;
            if dealer_target > 2 {
                return Err(PyValueError::new_err(format!(
                    "invalid dealer_target value: {dealer_target}"
                )));
            }

            let chamber_state = if let Some((bn, raw_p)) = &belief {
                let bn = *bn;
                if (bn as usize) > MAX_CHAMBER_LEN {
                    return Err(PyValueError::new_err(format!(
                        "BeliefState: length {bn} exceeds max {MAX_CHAMBER_LEN}"
                    )));
                }
                if bn > 0 && !raw_p.iter().any(|&(_, w)| w > 0) {
                    return Err(PyValueError::new_err(
                        "BeliefState: non-empty chamber requires at least one positive-weight particle",
                    ));
                }
                ChamberState::placeholder(bn)
            } else {
                let (raw_slots, unknown_live, unknown_blank, inverted0) = chamber;
                ChamberState::from_raw(&raw_slots, unknown_live, unknown_blank, inverted0)
                    .map_err(PyValueError::new_err)?
            };

            let rules = self.rules;
            let had_belief = belief.is_some();

            let eval_res: Option<EvalResult> = if cancel_fn.is_some() {
                let mut hooks = PyHooks::<true> {
                    cancel_fn,
                    progress_fn,
                    reload_fn,
                    reload_fn_takes_racks,
                    carry_win_fn,
                };
                py.detach(|| -> PyResult<Option<EvalResult>> {
                    let mut core = self
                        .inner
                        .lock()
                        .map_err(|_| PyRuntimeError::new_err("RustSolver mutex poisoned"))?;
                    let (ch_final, bid) = if let Some((bn, raw_p)) = belief {
                        normalize_particles_u64(
                            bn,
                            &raw_p,
                            turn,
                            rules.is_endless,
                            rules.dealer.knows_shell_when_one_remains,
                            rules.items.all_retain_turn,
                            &mut core.beliefs,
                        )
                    } else {
                        (chamber_state, 0)
                    };

                    let state = GameState {
                        chamber: ch_final,
                        dealer_knows: if had_belief {
                            0
                        } else {
                            (dealer_knows_raw & 0xFF) as u8
                        },
                        hp: [hp_p as u8, hp_d as u8],
                        max_hp,
                        sawed,
                        cuffed: [cuffed_p, cuffed_d],
                        turn,
                        dealer_used_medicine,
                        dealer_target: if had_belief {
                            DEALER_TARGET_NONE
                        } else {
                            dealer_target
                        },
                        dealer_prev_cigs,
                        items: [rack_p, rack_d],
                        belief_id: bid,
                    }
                    .normalize_for_rules(&rules, &mut core.beliefs);

                    validate_bounds(&state).map_err(PyValueError::new_err)?;
                    let out = if carry_win {
                        core.evaluate::<_, true>(state, &rules, &mut hooks)
                    } else {
                        core.evaluate::<_, false>(state, &rules, &mut hooks)
                    };
                    match out {
                        Ok(r) => Ok(Some(r)),
                        Err(EvalAbort::Cancelled) => Ok(None),
                        Err(EvalAbort::Error(err)) => Err(err),
                    }
                })?
            } else {
                let mut hooks = PyHooks::<false> {
                    cancel_fn: None,
                    progress_fn,
                    reload_fn,
                    reload_fn_takes_racks,
                    carry_win_fn,
                };
                py.detach(|| -> PyResult<Option<EvalResult>> {
                    let mut core = self
                        .inner
                        .lock()
                        .map_err(|_| PyRuntimeError::new_err("RustSolver mutex poisoned"))?;
                    let (ch_final, bid) = if let Some((bn, raw_p)) = belief {
                        normalize_particles_u64(
                            bn,
                            &raw_p,
                            turn,
                            rules.is_endless,
                            rules.dealer.knows_shell_when_one_remains,
                            rules.items.all_retain_turn,
                            &mut core.beliefs,
                        )
                    } else {
                        (chamber_state, 0)
                    };

                    let state = GameState {
                        chamber: ch_final,
                        dealer_knows: if had_belief {
                            0
                        } else {
                            (dealer_knows_raw & 0xFF) as u8
                        },
                        hp: [hp_p as u8, hp_d as u8],
                        max_hp,
                        sawed,
                        cuffed: [cuffed_p, cuffed_d],
                        turn,
                        dealer_used_medicine,
                        dealer_target: if had_belief {
                            DEALER_TARGET_NONE
                        } else {
                            dealer_target
                        },
                        dealer_prev_cigs,
                        items: [rack_p, rack_d],
                        belief_id: bid,
                    }
                    .normalize_for_rules(&rules, &mut core.beliefs);

                    validate_bounds(&state).map_err(PyValueError::new_err)?;
                    let out = if carry_win {
                        core.evaluate::<_, true>(state, &rules, &mut hooks)
                    } else {
                        core.evaluate::<_, false>(state, &rules, &mut hooks)
                    };
                    match out {
                        Ok(r) => Ok(Some(r)),
                        Err(EvalAbort::Cancelled) => Ok(None),
                        Err(EvalAbort::Error(err)) => Err(err),
                    }
                })?
            };

            let Some(res) = eval_res else {
                return Ok(None);
            };

            let children: Vec<PyChildTuple> = res
                .children
                .into_iter()
                .map(|c| {
                    (
                        c.action.kind as u8,
                        c.action.item.map(|i| i as u8),
                        c.action.steal.map(|i| i as u8),
                        c.value,
                        c.wasted,
                    )
                })
                .collect();

            Ok(Some((res.value, children, res.nodes)))
        }

        #[pyo3(signature = (reload_entries, topup=None, use_carried_racks=true, carry_reload_entries=None, carry_win_entries=None))]
        fn set_reload_table(
            &self,
            py: Python<'_>,
            reload_entries: &Bound<'_, PyAny>,
            topup: Option<PyTopupTuple>,
            use_carried_racks: bool,
            carry_reload_entries: Option<&Bound<'_, PyAny>>,
            carry_win_entries: Option<&Bound<'_, PyAny>>,
        ) -> PyResult<()> {
            let table = parse_reload_table(reload_entries, topup.clone(), use_carried_racks)?;
            let carry_reload_table =
                parse_optional_reload_table(carry_reload_entries, topup, use_carried_racks)?;
            let carry_win_model = parse_carry_win_model(carry_win_entries, use_carried_racks)?;
            py.detach(|| -> PyResult<()> {
                let mut core = self
                    .inner
                    .lock()
                    .map_err(|_| PyRuntimeError::new_err("RustSolver mutex poisoned"))?;
                core.set_reload_table(table, carry_reload_table, carry_win_model);
                Ok(())
            })
        }

        fn clear_memo(&self, py: Python<'_>) -> PyResult<()> {
            py.detach(|| -> PyResult<()> {
                let mut core = self
                    .inner
                    .lock()
                    .map_err(|_| PyRuntimeError::new_err("RustSolver mutex poisoned"))?;
                core.clear_memo();
                Ok(())
            })
        }

        fn memo_len(&self, py: Python<'_>) -> PyResult<usize> {
            py.detach(|| -> PyResult<usize> {
                let core = self
                    .inner
                    .lock()
                    .map_err(|_| PyRuntimeError::new_err("RustSolver mutex poisoned"))?;
                Ok(core.memo.len())
            })
        }
    }

    // ---------------------------------------------------------------------------
    // ReloadBatch PyClass — multi-threaded fixed-point reload sweep evaluator
    // ---------------------------------------------------------------------------

    #[pyclass(frozen)]
    pub struct ReloadBatch {
        rules: Rules,
        states: Vec<GameState>,
        schedule: Vec<usize>,
        scratches: Mutex<Vec<WorkerScratch>>,
        last_nodes: AtomicU64,
    }

    #[pymethods]
    impl ReloadBatch {
        /// Prepare a fixed batch of reload states for repeated fixed-point sweeps.
        /// Each tuple is `(hp_p, hp_d, max_hp, sawed, live, blank, items_p, items_d, turn)`.
        #[new]
        fn new(rules: &Bound<'_, PyAny>, states: Vec<PyReloadStateTuple>) -> PyResult<Self> {
            let parsed = parse_rules(rules)?;
            let mut parsed_states = Vec::with_capacity(states.len());

            for (hp_p, hp_d, max_hp, sawed, live, blank, items_p, items_d, turn_raw) in states {
                let total_shells = (live as usize) + (blank as usize);
                if total_shells > MAX_CHAMBER_LEN {
                    return Err(PyValueError::new_err(format!(
                        "ReloadBatch: chamber length {total_shells} exceeds max {MAX_CHAMBER_LEN}"
                    )));
                }
                let turn = Player::from_u8(turn_raw)
                    .ok_or_else(|| PyValueError::new_err(format!("invalid turn value: {turn_raw}")))?;
                let rack_p = ItemRack::from_raw(&items_p).map_err(PyValueError::new_err)?;
                let rack_d = ItemRack::from_raw(&items_d).map_err(PyValueError::new_err)?;

                let state = GameState {
                    chamber: ChamberState::new_unknown(live, blank),
                    dealer_knows: 0,
                    hp: [hp_p, hp_d],
                    max_hp,
                    sawed,
                    cuffed: [0, 0],
                    turn,
                    dealer_used_medicine: false,
                    dealer_target: DEALER_TARGET_NONE,
                    dealer_prev_cigs: rack_d.count(Item::Cigarettes),
                    items: [rack_p, rack_d],
                    belief_id: 0,
                }
                .canonical();

                validate_bounds(&state).map_err(PyValueError::new_err)?;
                parsed_states.push(state);
            }

            let schedule = build_schedule(&parsed_states);
            Ok(ReloadBatch {
                rules: parsed,
                states: parsed_states,
                schedule,
                scratches: Mutex::new(Vec::new()),
                last_nodes: AtomicU64::new(0),
            })
        }

        /// Evaluate every state in the batch against one frozen reload model/table
        /// (and optional `carry_win_entries`), releasing the GIL and returning `Vec<f64>` in exact input order.
        #[pyo3(signature = (reload_entries, topup=None, use_carried_racks=true, workers=0, progress_fn=None, carry_win_entries=None))]
        fn eval_sweep(
            &self,
            py: Python<'_>,
            reload_entries: &Bound<'_, PyAny>,
            topup: Option<PyTopupTuple>,
            use_carried_racks: bool,
            workers: usize,
            progress_fn: Option<Py<PyAny>>,
            carry_win_entries: Option<&Bound<'_, PyAny>>,
        ) -> PyResult<Vec<f64>> {
            let reload_table = parse_reload_table(reload_entries, topup, use_carried_racks)?;
            let carry_win_model = parse_carry_win_model(carry_win_entries, use_carried_racks)?;
            let cw_ref = if carry_win_model.is_empty() {
                None
            } else {
                Some(&carry_win_model)
            };
            let rules = self.rules;
            let progress_ref = progress_fn.as_ref();

            let (vals, nodes) = py.detach(|| -> PyResult<(Vec<f64>, u64)> {
                let mut scratches = self
                    .scratches
                    .lock()
                    .map_err(|_| PyRuntimeError::new_err("ReloadBatch mutex poisoned"))?;

                let cb = progress_ref.map(|func| {
                    move |done: usize, total: usize| -> PyResult<()> {
                        Python::attach(|py| {
                            func.bind(py).call1((done, total))?;
                            Ok(())
                        })
                    }
                });

                eval_reload_sweep(
                    &rules,
                    &self.states,
                    &self.schedule,
                    &reload_table,
                    cw_ref,
                    workers,
                    &mut scratches,
                    cb,
                )
                .map_err(|abort| match abort {
                    SweepAbort::MissingReload {
                        hp_p,
                        hp_d,
                        max_hp,
                        sawed,
                    } => PyKeyError::new_err(format!(
                        "reload_value: ({hp_p}, {hp_d}, {max_hp}, {sawed}) is outside the reload table"
                    )),
                    SweepAbort::Callback(err) => err,
                })
            })?;

            self.last_nodes.store(nodes, AtomicOrdering::Relaxed);
            Ok(vals)
        }

        fn last_nodes(&self) -> u64 {
            self.last_nodes.load(AtomicOrdering::Relaxed)
        }
    }

    pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
        m.add_class::<RustSolver>()?;
        m.add_class::<ReloadBatch>()?;
        Ok(())
    }
}

#[cfg(feature = "python")]
#[pyo3::pymodule]
fn bsc_rs(m: &pyo3::Bound<'_, pyo3::types::PyModule>) -> pyo3::PyResult<()> {
    py_ext::register(m)
}
