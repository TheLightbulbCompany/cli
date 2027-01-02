"""Runs the repo's Rust suites on a Windows or Linux machine against the Rust program and against the Blood one, and
compares them test by test. Run from the repo's root:
    python blood/suites.py LOGDIR rust|blood [suite...]
    python blood/suites.py LOGDIR compare
`compare` exits 1 when Blood fails a test that Rust passes. A test that failed is run again by itself;
the table says when that passed. blood/RESULTS.md has the numbers."""
import glob, json, os, re, signal, subprocess, sys

LIMIT = 600  # seconds a suite
out = os.path.abspath(sys.argv[1])
what = sys.argv[2]
suites = sys.argv[3:] or sorted(os.path.basename(p)[:-3] for p in glob.glob("tests/*.rs"))
WINDOWS = os.name == "nt"
starter = "target/debug/lightbulbw.exe"  # Windows only


def sweep():
    """No suite inherits what an earlier one left running. Only for a machine of its own."""
    if os.environ.get("CI"):
        for name in ("lightbulb", "lightbulbw", "bloodline", "bloodlinew"):
            subprocess.run(["taskkill", "/F", "/T", "/IM", name + ".exe"] if WINDOWS else ["pkill", "-9", "-x", name], capture_output=True)


def run(log, env, suite, *args):
    with open(log, "w", encoding="utf-8") as f:
        p = subprocess.Popen(["cargo", "test", "--test", suite, "--", *args], stdout=f, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, env=env, start_new_session=not WINDOWS)
        try:
            p.wait(LIMIT)
        except subprocess.TimeoutExpired:
            if WINDOWS:
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(p.pid)], capture_output=True)
            else:
                os.killpg(p.pid, signal.SIGKILL)
            f.write("\nTIMED OUT\n")
    sweep()
    text = open(log, encoding="utf-8", errors="replace").read()
    got = {}
    for name in re.findall(r"^test (\S+)(?: - should panic)? \.\.\. ", text, re.M):
        got[name] = "FAILED"  # until its result is found: a run that was cut off has none
    for name, r in re.findall(r"^test (\S+)(?: - should panic)? \.\.\. .*?(ok|FAILED|ignored)\b[^\n]*$", text, re.M):
        got[name] = r
    listed = re.search(r"^failures:\n((?:    \S+\n)+)", text, re.M)
    for name in listed[1].split() if listed else []:
        got[name] = "FAILED"
    if "TIMED OUT" in text or "test result:" not in text:
        got["(the suite did not finish)"] = "FAILED"
    return got


def program(who):
    env = dict(os.environ)
    env.pop("LIGHTBULB_TEST_BIN", None)
    if who == "blood":
        env["LIGHTBULB_TEST_BIN"] = os.path.abspath("blood/out/bloodline" + (".exe" if WINDOWS else ""))
    os.makedirs(f"{out}/{who}", exist_ok=True)
    all_ = {}
    for s in suites:
        if who == "blood" and WINDOWS:  # beside the Rust program; `upgrade` starts from that program, with its own
            with open(starter, "wb") as f:
                f.write(rust_starter if s == "upgrade" else open("blood/out/bloodlinew.exe", "rb").read())
        got = run(f"{out}/{who}/{s}.log", env, s)
        for name in [n for n, r in got.items() if r == "FAILED" and not n.startswith("(")]:
            again = run(f"{out}/{who}/{s}.{re.sub(r'[^a-z0-9_]', '-', name)}.again.log", env, s, "--exact", name)
            if again.get(name) == "ok":
                got[name] = "alone"
        all_[s] = got
        print(who, s, {r: list(got.values()).count(r) for r in ("ok", "alone", "FAILED", "ignored")}, flush=True)
    return all_


if what != "compare":
    rust_starter = open(starter, "rb").read() if WINDOWS else b""
    try:
        got = program(what)
    finally:
        if WINDOWS:
            open(starter, "wb").write(rust_starter)
    json.dump(got, open(f"{out}/{what}.json", "w"), indent=1)
    sys.exit(0)

rust, blood = (json.load(open(f"{out}/{who}.json")) for who in ("rust", "blood"))
suites = [s for s in suites if s in rust and s in blood]
lines = ["| Suite | Rust | Blood | Blood fails, Rust passes |", "| --- | --- | --- | --- |"]
worse, sums = [], [0, 0, 0, 0]
for s in suites:
    cell = []
    for i, got in enumerate((rust[s], blood[s])):
        ran = [r for r in got.values() if r != "ignored"]
        ok, alone = ran.count("ok") + ran.count("alone"), ran.count("alone")
        sums[2 * i] += ok
        sums[2 * i + 1] += len(ran)
        cell.append(f"{ok}/{len(ran)}" + (f" ({alone} only by itself)" if alone else ""))
    bad = [n for n, r in blood[s].items() if r == "FAILED" and rust[s].get(n) != "FAILED"]
    worse += [f"{s}: {n}" for n in bad]
    lines.append(f"| {s} | {cell[0]} | {cell[1]} | {', '.join(bad)} |")
lines.append(f"| **Total** | {sums[0]}/{sums[1]} | {sums[2]}/{sums[3]} | {len(worse)} |")
both = [f"{s}: {n}" for s in suites for n, r in rust[s].items() if r == "FAILED"]
lines += ["", "Rust fails: " + (", ".join(both) or "none")]
text = "\n".join(lines) + "\n"
open(f"{out}/summary.md", "w", encoding="utf-8").write(text)
print(text)
sys.exit(1 if worse else 0)
