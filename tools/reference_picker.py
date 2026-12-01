"""Read-only oracle for the installed Python picker, run from its checkout."""
import contextlib
import json
from pathlib import Path
import struct
import sys


def load_reference():
    sys.path.insert(0, str(Path.cwd()))
    import calc_engine

    if (calc_engine._rs is None or not calc_engine._HAS_PREV_CIGS
            or not calc_engine._PHONE_IN_ENGINE or not calc_engine._HAS_CARRY_WIN):
        raise RuntimeError("The live v5 Python picker with dealer beliefs and carry-win is required")

    # Read the table the live engine expects, using its shipped copy if the cache
    # has no exact match. The oracle must never install or rebuild a table.
    from buckshotcalc.engine import solver as engine

    rules = calc_engine.load_rules()
    cache_path = engine._cache_path(rules, calc_engine.GameMode.DOUBLE_OR_NOTHING)
    if not cache_path.is_file():
        cache_path = Path(engine.__file__).resolve().parents[1] / "tables" / cache_path.name
    if engine._load_model_file(
        cache_path, rules, calc_engine.GameMode.DOUBLE_OR_NOTHING, engine._engine_fingerprint()
    ) is None:
        raise RuntimeError(f"Live v5 reload table missing or invalid: {cache_path}")
    engine._cache_dir = lambda: cache_path.parent
    calc_engine._install_tables = lambda: 0
    return calc_engine


def reference_solve(calc, args):
    # The public result prints one decimal place. Observe the value of the
    # child that calc_engine.solve selects after applying its tie preferences.
    original = calc._reorder_ties
    selected = []

    def observe(*a, **kw):
        ordered = original(*a, **kw)
        if ordered:
            selected.append(ordered[0].value)
        return ordered

    out = {}
    py_args = dict(args, dealer_phones=[dict(dist) for dist in args.get("dealer_phones", [])])
    calc._reorder_ties = observe
    try:
        calc.solve(out=out, **py_args)
    finally:
        calc._reorder_ties = original
    return {
        "commands": calc.action_commands(out["action"]) if out else None,
        "value_bits": struct.pack(">d", selected[0]).hex() if selected else None,
    }


if __name__ == "__main__":
    with contextlib.redirect_stdout(sys.stderr):
        calc = load_reference()
    for line in sys.stdin:
        try:
            with contextlib.redirect_stdout(sys.stderr):
                result = reference_solve(calc, json.loads(line))
        except Exception as e:
            result = {"error": repr(e)}
        print(json.dumps(result), flush=True)
