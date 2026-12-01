extends Node

# AUTO-PLAY EXECUTOR. Never decides and never reads hidden state: it only carries out
# the move the overlay's solver chose (from player-visible info) by calling the same
# functions a mouse click reaches, gated on the same interactionAllowed flags a human
# is gated by. Commands arrive as JSON lines from 127.0.0.1:47601 (the overlay):
#   {"cmd":"shoot","target":"dealer"|"self","id":N}
#   {"cmd":"use","item":"<game item name>","id":N}
#   {"cmd":"steal","item":"<game item name>","id":N}   (follows a "use adrenaline")
#   {"cmd":"cancel"}
#   {"cmd":"auto","on":true|false}   overlay AUTO toggle (false = paused: do nothing at all)
#   {"cmd":"restart"}                 after a death: start a fresh Double or Nothing run
#   {"cmd":"target","score":N}       cash out once the winnings reach N (0 = never cash out).
#                                    Cashing out is done with the Steam leaderboard upload
#                                    switched off (EndingManager.gd:175 gates it on
#                                    GlobalVariables.using_steam); restored after the run.
# While AUTO is on it also does the chores: take items out of the briefcase, place them,
# and answer the double-or-nothing prompt (double until the stop target is reached).

const PORT := 47601
var _peer := StreamPeerTCP.new()
var _buf := ""
var _retry_at := 0
var _queue: Array = []
var _last_act := 0
var _shot_target := ""   # set after we grabbed the shotgun for a "shoot" command
var _auto := false
var _restart := 0        # 0 idle, 1 waiting to start a new run
var _restart_at := 0
var _target := 0
var _steam_off := false
var _cashing := false     # cashed out: open the briefcase and finish the ending so the cash is saved
const MAIN_SCENE := "res://scenes/main.tscn"

func _restore_steam() -> void:
	if _steam_off:
		GlobalVariables.using_steam = true   # the cashed-out run is over
		_steam_off = false

func _process(_delta: float) -> void:
	_net()
	var tree := Engine.get_main_loop() as SceneTree
	if _steam_off:
		var sc = tree.current_scene
		if sc == null or sc.scene_file_path != MAIN_SCENE:
			_restore_steam()
	var now := Time.get_ticks_msec()
	if now - _last_act < 300: return
	if _cashing:
		_finish_cashout(tree, now)
		return
	if not _auto: return
	if _restart > 0:
		_do_restart(tree, now)
		return
	var cs := tree.current_scene
	if cs == null or not is_instance_valid(cs) or not cs.is_node_ready():
		return                                   # scene changing: touch nothing
	var im = _node(tree, "im", ["itemInteraction", "fs_dec"])
	if im == null:
		_menu_start(tree)
		return
	var bs := []
	_branches(cs, bs)
	if _chores(tree, im, bs): _last_act = now; return
	if _navigate(tree, im, bs): _last_act = now + 1200; return   # let each step's animation finish
	if _queue.is_empty() and _shot_target == "": return
	if _step(tree, im, bs): _last_act = now

func _net() -> void:
	_peer.poll()
	var st := _peer.get_status()
	if st == StreamPeerTCP.STATUS_CONNECTED:
		var n := _peer.get_available_bytes()
		if n > 0:
			_buf += _peer.get_utf8_string(n)
			while _buf.find("\n") >= 0:
				var i := _buf.find("\n")
				var line := _buf.substr(0, i)
				_buf = _buf.substr(i + 1)
				var m = JSON.parse_string(line)
				if typeof(m) != TYPE_DICTIONARY: continue
				if m.get("cmd") == "cancel":
					_queue.clear()   # keep _shot_target: a raised shotgun must still be aimed
					_say({"ev": "cancelled"})
				elif m.get("cmd") == "auto":
					_auto = bool(m.get("on"))
					if not _auto: _queue.clear(); _shot_target = ""; _restart = 0
					_say({"ev": "auto", "on": _auto})
				elif m.get("cmd") == "target":
					_target = int(m.get("score", 0))
					_say({"ev": "target", "score": _target})
				elif m.get("cmd") == "name":
					# The signature machine has A-Z buttons and 6 slots (SignatureManager.gd); anything
					# else could never be typed and would leave the bot stuck at the waiver.
					var clean := ""
					for ch in str(m.get("name", "")).to_upper():
						if ch >= "A" and ch <= "Z" and clean.length() < 6: clean += ch
					if clean != "": _name = clean
					_say({"ev": "name", "name": _name})
				elif m.get("cmd") == "restart":
					_queue.clear(); _shot_target = ""
					_restart = 1; _restart_at = Time.get_ticks_msec() + 4000
					_say({"ev": "restarting"})
				else:
					_queue.append(m)
	elif st == StreamPeerTCP.STATUS_NONE or st == StreamPeerTCP.STATUS_ERROR:
		# Lost the overlay: forget anything it asked for; a fresh "auto on" is required.
		if _auto or not _queue.is_empty() or _shot_target != "":
			_auto = false; _queue.clear(); _buf = ""; _shot_target = ""
		var now := Time.get_ticks_msec()
		if now >= _retry_at:
			_retry_at = now + 2000
			_peer = StreamPeerTCP.new()
			_peer.connect_to_host("127.0.0.1", PORT)

# Every action is logged to the game log and the overlay before it runs, so a crash
# pinpoints the last call.
func _act(what: String) -> void:
	print("[auto] ", what)
	_say({"ev": "act", "what": what})

func _say(d: Dictionary) -> void:
	if _peer.get_status() == StreamPeerTCP.STATUS_CONNECTED:
		_peer.put_data((JSON.stringify(d) + "\n").to_utf8_buffer())

# Tree access must never dereference stale objects: a property is tested with `in`
# (existence only, no value read), searches stay inside the current scene, nothing
# runs while a scene is changing, and found nodes are cached + is_instance_valid-checked.
# (Reading every node's properties during a scene change crashed the game under Wine.)
var _cache := {}

func _find_with(n: Node, props: Array) -> Node:
	if n == null or not is_instance_valid(n) or not n.is_inside_tree(): return null
	var ok := true
	for p in props:
		if not (p in n):
			ok = false
			break
	if ok: return n
	for c in n.get_children():
		var r = _find_with(c, props)
		if r != null: return r
	return null

func _node(tree: SceneTree, key: String, props: Array) -> Node:
	var n = _cache.get(key)
	if n != null and is_instance_valid(n) and n.is_inside_tree(): return n
	n = _find_with(tree.current_scene, props)
	_cache[key] = n
	return n

func _rm(tree: SceneTree) -> Node:
	return _node(tree, "rm", ["health_player", "shellSpawner", "deskUI_parent", "deskUI_shotgun"])

func _interact(im, alias: String, label: String = "") -> bool:
	_act(label if label != "" else alias)
	im.call("InteractWith", alias)
	return true

func _branches(n: Node, out: Array) -> void:
	if n is InteractionBranch: out.append(n)
	for c in n.get_children(): _branches(c, out)

func _allowed(b) -> bool:
	return b.get("interactionAllowed") and not b.get("interactionInvalid")

# After a death the game itself returns to the bathroom (TempDeathScreen / revival);
# nothing to force. The navigation chores walk back in like a human would.
func _do_restart(_tree: SceneTree, now: int) -> void:
	if now < _restart_at: return
	_restore_steam()
	_restart = 0
	_say({"ev": "ready_for_new_run"})

const MENU_SCENE := "res://scenes/menu.tscn"

# Main menu: press its own Start (MenuManager.Start = ClearSave + load main scene).
func _menu_start(tree: SceneTree) -> bool:
	var sc := tree.current_scene
	if sc == null or sc.scene_file_path != MENU_SCENE: return false
	var menu = _find_with(sc, ["screens", "savefile"])
	if menu == null or not menu.has_method("Start"): return false
	_act("menu Start")
	menu.call("Start")
	_last_act = Time.get_ticks_msec() + 8000
	_say({"ev": "menu_start"})
	return true

var _name := "PLAYER"     # waiver signature; set by the overlay ({"cmd":"name"})
var _sign_idx := 0

# Walk from wherever the game is to a Double or Nothing round, the way a human clicks.
func _navigate(tree: SceneTree, im, bs: Array) -> bool:
	var scene := tree.current_scene
	if scene != null and scene.scene_file_path != MAIN_SCENE:
		return _menu_start(tree)                   # ending/credits lead back to the menu by themselves
	var rm = _rm(tree)
	var endless := rm != null and bool(rm.get("endless"))
	var allowed := {}
	for b in bs:
		if b.get("interactionAllowed"):
			allowed[b.get("interactionAlias")] = b
	if allowed.has("pill choice yes"):
		return _interact(im, "pill choice yes")
	if not endless and allowed.has("pill bottle"):
		return _interact(im, "pill bottle")
	if endless and allowed.has("bathroom door"):
		return _interact(im, "bathroom door")
	if allowed.has("backroom door"):
		if rm != null and rm.get("playerData") != null and rm.get("playerData").get("hasSignedWaiver"):
			rm.get("playerData").set("playername", " " + _name)   # same format SignatureManager.gd:138 writes
		return _interact(im, "backroom door")
	if allowed.has("release form on table"):
		_sign_idx = 0
		return _interact(im, "release form on table")
	if allowed.has("signature machine button") and _sign_idx <= _name.length():
		# Each letter once, then ENTER exactly once. The buttons stay clickable while the
		# waiver animates away; re-pressing ENTER re-submits it and crashed the round start.
		var sign = im.get("sign")
		var want := _name[_sign_idx] if _sign_idx < _name.length() else ""
		for b in bs:
			if b.get("interactionAlias") != "signature machine button" or not b.get("interactionAllowed"): continue
			var letter = b.get("signatureButton_letterAlias")
			var special = b.get("signatureButton_specialAlias")
			if (want != "" and str(letter).to_upper() == want) or (want == "" and special == "enter"):
				_act("sign " + (want if want != "" else "enter"))
				sign.call("GetInput", letter if want != "" else "", "" if want != "" else "enter")
				var btn = b.get("assignedSignatureButton")
				if btn != null: btn.call("Press")
				_sign_idx += 1
				return true
	return false

# Briefcase intake + placing items + doubling until target: no decision involved.
func _chores(tree: SceneTree, im, bs: Array) -> bool:
	for b in bs:
		if b.get("interactionAlias") == "double yes" and b.get("interactionAllowed"):
			var rm = _rm(tree)
			var score := int(rm.get("double_or_nothing_score")) if rm != null else 0
			if _target > 0 and score >= _target:
				GlobalVariables.using_steam = false   # no leaderboard upload for a bot run
				_steam_off = true
				_interact(im, "double no")
				_auto = false                         # target reached: stop
				_cashing = true
				_queue.clear(); _shot_target = ""
				_say({"ev": "cashed_out", "score": score, "target": _target})
			else:
				_interact(im, "double yes")
				_say({"ev": "doubled", "score": score, "target": _target})
			return true
	for b in bs:
		if b.get("interactionAlias") == "briefcase intake" and b.get("interactionAllowed"):
			return _interact(im, "briefcase intake")
	for b in bs:
		if b.get("isGrid") and _allowed(b):
			_act("grid " + str(b.get("gridIndex")))
			im.call("InteractWithGrid", b.get("gridIndex"))
			return true
	return false

# After "double no" the game still needs the briefcase opened (BriefcaseMachine.gd: two latches,
# then the lid -> EndingManager.BeginEnding -> FinalScore saves the cash) and a key press on the
# ending screen (EndingManager._unhandled_input -> ExitGame -> menu). Leaderboard upload stays off:
# using_steam is only restored once the scene leaves main.tscn.
func _finish_cashout(tree: SceneTree, now: int) -> void:
	var cs := tree.current_scene
	if cs == null or cs.scene_file_path != MAIN_SCENE:
		_cashing = false
		return
	# Steam back on right after the score is final: EndingManager.FinalScore sets cash_gl and checks
	# using_steam for the leaderboard upload in the same frame (no await), so the upload stays
	# blocked, while the achievements (BeginEnding, ~4 s later: ach6 doubled, ach7 cash-out over 1M)
	# need using_steam on (AchievementManager.gd).
	var ending = _find_with(cs, ["waitingForInput", "label_array"])
	if _steam_off and ending != null and int(ending.get("cash_gl")) > 0:
		_restore_steam()
		_act("score final: steam back on for achievements (no leaderboard upload)")
	var im = _node(tree, "im", ["itemInteraction", "fs_dec"])
	if im == null: return
	var bs := []
	_branches(cs, bs)
	for alias in ["latch left", "latch right", "briefcase lid"]:
		for b in bs:
			if b.get("interactionAlias") == alias and b.get("interactionAllowed"):
				_interact(im, alias)
				_last_act = now + 800
				return
	if ending != null and ending.get("waitingForInput"):
		ending.set("waitingForInput", false)
		_act("ending: continue")
		ending.call("ExitGame")
		_cashing = false
		var rm = _rm(tree)
		_say({"ev": "cashout_saved", "score": int(rm.get("double_or_nothing_score")) if rm != null else 0})

func _can_aim(im, bs: Array) -> bool:
	if im.get("fs_dec"): return false
	for b in bs:
		var a = b.get("interactionAlias")
		if (a == "text dealer" or a == "text you") and b.get("interactionAllowed"):
			return true
	return false

func _desk_ready(tree: SceneTree) -> bool:
	var rm = _rm(tree)
	if rm == null: return false
	var ui = rm.get("deskUI_parent")
	return ui != null and is_instance_valid(ui) and ui.visible

func _shotgun_ready(bs: Array) -> bool:
	for b in bs:
		if b.get("interactionAlias") == "shotgun" and b.get("interactionAllowed"):
			return true
	return false

func _pickup_item(ii, b, cmd: String, m: Dictionary) -> bool:
	var item_name = b.get("itemName")
	_act("item " + str(item_name))
	ii.call("PickupItemFromTable", b.get_parent(), item_name)
	_queue.pop_front()
	_say({"ev": "done", "cmd": cmd, "item": m.get("item"), "id": m.get("id")})
	return true

func _step(tree: SceneTree, im, bs: Array) -> bool:
	var ii = im.get("itemInteraction")
	# finish a shot we started: the target text appears after the shotgun is raised
	if _shot_target != "":
		if _can_aim(im, bs):
			_interact(im, "text dealer" if _shot_target == "dealer" else "text you", "shoot " + _shot_target)
			_say({"ev": "done", "cmd": "shoot", "target": _shot_target})
			_shot_target = ""
			return true
		return false
	var m: Dictionary = _queue[0]
	var cmd = m.get("cmd")
	if cmd == "steal":
		if ii == null or not ii.get("stealing"):
			# Normal turn with no steal step open: this steal is stale (its adrenaline failed).
			if _shotgun_ready(bs):
				_queue.pop_front()
				_say({"ev": "dropped", "cmd": "steal", "item": m.get("item")})
				return true
			return false
		for b in bs:
			if b.get("interactionAlias") == "item" and b.get("interactionAllowed") and not b.get("isPlayerSide") and b.get("itemName") == m.get("item"):
				return _pickup_item(ii, b, "steal", m)
		return false
	# Gun already raised (e.g. paused between grab and aim): just aim. Only when it really is
	# raised: the desk UI is hidden (ClearDeskUI runs on GrabShotgun) and the gun isn't pickable.
	# The aim targets' interactionAllowed can be stale (fresh scene, after briefcase/items): 19 of
	# 1,214 shots fired without a grab and the game skipped the shell ejection.
	if cmd == "shoot" and _can_aim(im, bs) and not _desk_ready(tree) and not _shotgun_ready(bs):
		_shot_target = "dealer" if m.get("target") == "dealer" else "self"
		_queue.pop_front()
		return true
	# Act only while the game shows the player's desk UI: RoundManager.SetupDeskUI() runs at
	# exactly the three moments a human may act (end of ShellLoader.LoadShells, end of
	# BeginPlayerTurn, after an own item animation) and ClearDeskUI() runs the moment the
	# gun or an item is picked up. Cursor / interactionAllowed flags stay stale through the
	# dealer's turn and the load animation, so they are not enough on their own.
	if not _desk_ready(tree): return false
	# shoot / use need the player's normal turn: the shotgun is pickable
	if not _shotgun_ready(bs): return false
	if cmd == "shoot":
		_interact(im, "shotgun", "grab shotgun")
		_shot_target = "dealer" if m.get("target") == "dealer" else "self"
		_queue.pop_front()
		return true
	if cmd == "use":
		var want = m.get("item")
		var present := false
		for b in bs:
			if b.get("interactionAlias") == "item" and b.get("isPlayerSide") and b.get("itemName") == want:
				if _allowed(b):
					return _pickup_item(ii, b, "use", m)
				present = true
		if present:
			return false   # on the table but not clickable yet (load animation): wait
		_queue.pop_front()
		_say({"ev": "failed", "cmd": "use", "item": want, "id": m.get("id"), "why": "item not usable now"})
		return true
	_queue.pop_front()
	return true
