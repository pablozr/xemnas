#!/usr/bin/env python3
"""Fill the dogfood diary from the local app database (read-only, stdlib only).

Usage:
  python tools/dogfood-report.py            print the block to stdout
  python tools/dogfood-report.py --write    rewrite the block in the diary
  --db PATH   database (default: $XEMNAS_DATA_DIR or %LOCALAPPDATA%/xemnas, then state/app.db)
  --doc PATH  diary (default: docs/operacao/dogfood-log.md)
  --outbox PATH  capture outbox (default: `outbox/` next to the database's `state/`)

The block between `<!-- dogfood:auto:start -->` and `<!-- dogfood:auto:end -->`
is regenerated from scratch on every run, so running it once or ten times gives
the same file. Only numeric aggregates are written: never questions, choices,
paths, project names or ids.

Metric definitions follow the in-app Diagnostics (storage-sqlite/src/diagnostics.rs):
latency is candidate `created_at` minus capture `received_at`; review time is
decision `confirmed_at` minus candidate `created_at`; noise is dismissed over
decided (accepted, edited_and_accepted, dismissed); losses are failed jobs and
assessments that actually failed (a skipped analysis is not a loss). Rejected counts
the files in `outbox/rejected/` per local
day of their `rejected_at` (captures the app refused, never in the database); the line
below the table gives the outbox right now: pending files (waiting for the app to open,
oldest by `observed_at`, else file mtime) and rejected files per reason code. Only
counts and codes are read from the outbox; a rejected diagnostic may also carry
`canonical_path` and `project_candidate`, which this report ignores (only `code`
enters the document). The quarantine (`unregistered/`) adds only
"Aguardando registro: N capturas em M pasta(s)." — never a folder name.
Percentiles use the same nearest-rank rule
(index = round((n - 1) * p)). Days are local-time days; the database stores UTC.

Session coverage compares, per local day, the Claude Code transcripts modified
that day (`~/.claude/projects/**/*.jsonl`, without `subagents/`) with the hook
checkpoints modified that day (`adapter/claude-code/*.json`) **by session id**:
a checkpoint counts only when the same session also has a transcript that day,
so a backfill cannot inflate the number, and coverage never exceeds 100%. Agent
sessions (OpenBot) and temporary/scratch folders leave both the denominator and
the injection count. A day with sessions and no
capture stays in the table with 0%. The alarm line below the table appears when
the `install-hooks --check` equivalent fails, when an installed binary is more
than 7 days older than the last `apps/` commit, or when a day has coverage
below 50%. Only counts enter the document, never a path or a session id.
"""

import argparse
import json
import os
import sqlite3
import subprocess
import sys
from collections import defaultdict
from datetime import datetime, timedelta, timezone
from pathlib import Path

START = "<!-- dogfood:auto:start -->"
END = "<!-- dogfood:auto:end -->"
DEFAULT_DOC = Path(__file__).resolve().parent.parent / "docs" / "operacao" / "dogfood-log.md"
DASH = "—"

HEADER = [
    "Dia", "Capturas", "Candidatos", "Confirmados", "Descartados", "Ruído",
    "Auto", "Desfeitos", "Latência p50/p95", "Revisão p50/p95",
    "Injeções", "Tokens", "Omitidos", "MCP", "MCP respondidas", "Rejeitadas", "Perdas",
    "Sessões", "Vistas", "Cobertura",
]

HOOKS = (("UserPromptSubmit", "prompt"), ("Stop", "stop"), ("SessionEnd", "session-end"))


def default_db():
    root = os.environ.get("XEMNAS_DATA_DIR") or os.path.join(
        os.environ.get("LOCALAPPDATA") or os.path.expanduser("~"), "xemnas"
    )
    return Path(root) / "state" / "app.db"


def parse(stamp):
    """RFC3339 text to an aware datetime, or None when unparseable."""
    try:
        return datetime.fromisoformat(stamp.replace("Z", "+00:00"))
    except (ValueError, AttributeError):
        return None


def day_of(stamp, tz):
    moment = parse(stamp)
    if moment is None:
        return None
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=datetime.now().astimezone().tzinfo)
    return moment.astimezone(tz).date().isoformat()


def percentile(values, fraction):
    ordered = sorted(values)
    return ordered[int((len(ordered) - 1) * fraction + 0.5)]


def human(ms):
    seconds = ms / 1000
    if seconds < 60:
        return f"{seconds:.0f} s"
    if seconds < 3600:
        return f"{seconds / 60:.1f} min"
    return f"{seconds / 3600:.1f} h"


def spread(values):
    if not values:
        return DASH
    return f"{human(percentile(values, 0.5))} / {human(percentile(values, 0.95))}"


def has_table(db, name):
    row = db.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name=?", (name,))
    return row.fetchone() is not None


def collect(db, tz):
    """Per-day aggregates keyed by local date."""
    days = defaultdict(lambda: defaultdict(int))
    lists = defaultdict(lambda: defaultdict(list))

    def count(sql, key, amount_column=False):
        for row in db.execute(sql):
            day = day_of(row[0], tz)
            if day:
                days[day][key] += row[1] if amount_column else 1

    count("SELECT received_at FROM capture_receipts", "captures")
    count("SELECT created_at FROM decision_candidates", "created")
    count("SELECT updated_at FROM decision_candidates "
          "WHERE status IN ('accepted','edited_and_accepted')", "accepted")
    count("SELECT updated_at FROM decision_candidates WHERE status = 'dismissed'", "dismissed")
    count("SELECT created_at FROM auto_reviews WHERE verdict IN ('accepted','discarded')", "auto")
    count("SELECT undone_at FROM auto_reviews WHERE undone_at IS NOT NULL", "undone")
    count("SELECT created_at FROM context_injections", "injections")
    count("SELECT created_at, tokens FROM context_injections", "tokens", True)
    count("SELECT created_at, omitted FROM context_injections", "omitted", True)
    count("SELECT updated_at FROM jobs WHERE state = 'failed'", "lost")
    count("SELECT finished_at FROM assessments WHERE outcome = 'failed'", "lost")

    latency = (
        "SELECT dc.created_at, r.received_at FROM decision_candidates dc "
        "JOIN capture_receipts r ON r.capture_id = dc.capture_id"
    )
    review = (
        "SELECT d.confirmed_at, dc.created_at FROM engineering_decisions d "
        "JOIN decision_candidates dc ON dc.id = d.candidate_id"
    )
    for key, sql in (("latency", latency), ("review", review)):
        for end, start in db.execute(sql):
            end_at, start_at = parse(end), parse(start)
            day = day_of(end, tz)
            if end_at and start_at and day:
                lists[day][key].append(int((end_at - start_at).total_seconds() * 1000))

    if has_table(db, "agent_queries"):
        for stamp, outcome in db.execute("SELECT created_at, outcome FROM agent_queries"):
            day = day_of(stamp, tz)
            if day:
                days[day]["mcp"] += 1
                days[day]["mcp_answered"] += outcome == "answered"
    return days, lists


def outbox_files(outbox, folder):
    """The `*.json` files of an outbox folder, or [] when it does not exist."""
    try:
        return sorted(Path(outbox, folder).glob("*.json"))
    except OSError:
        return []


def read_json(path):
    try:
        data = json.loads(path.read_text(encoding="utf-8-sig"))
    except (OSError, ValueError):
        return {}
    return data if isinstance(data, dict) else {}


def count_rejected(outbox, tz, days):
    """Rejected files per local day of `rejected_at`; unreadable ones have no day."""
    for path in outbox_files(outbox, "rejected"):
        stamp = read_json(path).get("rejected_at")
        day = day_of(stamp, tz) if isinstance(stamp, str) else None
        if day:
            days[day]["rejected"] += 1


def mtime_day(path, tz):
    """Local date of a file's modification time, or None."""
    try:
        return datetime.fromtimestamp(path.stat().st_mtime, tz).date().isoformat()
    except OSError:
        return None


# Sessions that never count for coverage or injection: OpenBot agents, the
# transient scratch/temp folders and their worktrees.
EXCLUDED_CWD_MARKERS = (
    "/openbot/agents/",
    "/appdata/local/temp/",
    "/appdata/roaming/claude/scratch-workspaces/",
    "/appdata/local/claude-data/",
    "/.t3/",
)


def session_identity(path):
    """`(session_id, cwd)` from the first lines; the file stem is the fallback."""
    session = path.stem
    try:
        with path.open(encoding="utf-8-sig", errors="replace") as handle:
            for _ in range(50):
                line = handle.readline()
                if not line:
                    break
                try:
                    value = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(value, dict):
                    continue
                session_id = value.get("sessionId")
                if isinstance(session_id, str) and session_id:
                    session = session_id
                cwd = value.get("cwd")
                if isinstance(cwd, str) and cwd:
                    return session, cwd
    except OSError:
        return None
    return session, None


def excluded_session(cwd):
    """Whether the session's working directory is an agent or a temporary one."""
    if not isinstance(cwd, str):
        return False
    text = cwd.replace("\\", "/").lower()
    return any(marker in text for marker in EXCLUDED_CWD_MARKERS)


def coverage_days(projects, checkpoints, tz, days):
    """Coverage per day, intersected by session id; returns the excluded ids.

    A checkpoint only counts when the same session also has a transcript
    modified that day, so a backfill cannot inflate the coverage. The
    intersection is naturally at most 100%.
    """
    session_sets = defaultdict(set)
    excluded = set()
    if projects is not None and Path(projects).is_dir():
        for path in Path(projects).rglob("*.jsonl"):
            if "subagents" in path.parts:
                continue
            day = mtime_day(path, tz)
            if not day:
                continue
            identity = session_identity(path)
            if identity is None:
                continue
            session, cwd = identity
            if excluded_session(cwd):
                excluded.add(session)
                continue
            session_sets[day].add(session)
    hook_sets = defaultdict(set)
    if checkpoints is not None and Path(checkpoints).is_dir():
        for path in Path(checkpoints).glob("*.json"):
            day = mtime_day(path, tz)
            if day:
                hook_sets[day].add(path.stem)
    for day, sessions in session_sets.items():
        days[day]["sessions"] = len(sessions)
        days[day]["hook_sessions"] = len(hook_sets[day] & sessions)
    return excluded


def coverage_cells(showing, data):
    """`Sessões`, `Vistas` and `Cobertura` for one day (dashes without inputs)."""
    if not showing:
        return [DASH, DASH, DASH]
    sessions = data["sessions"]
    hooked = data["hook_sessions"]
    coverage = f"{min(hooked / sessions, 1.0):.0%}" if sessions else DASH
    return [sessions, hooked, coverage]


def executable_of(command):
    """The executable path of a hook command, quoted or not."""
    text = command.strip()
    if text.startswith('"'):
        return text[1:].split('"', 1)[0]
    return text.split(" ", 1)[0]


def hooks_installed(settings):
    """The Python twin of `xemnas-mcp install-hooks --check`, counts only."""
    data = read_json(Path(settings)) if settings is not None else {}
    hooks = data.get("hooks") if isinstance(data, dict) else None
    if not isinstance(hooks, dict):
        return False
    for event, subcommand in HOOKS:
        groups = hooks.get(event)
        commands = []
        if isinstance(groups, list):
            for group in groups:
                if isinstance(group, dict) and isinstance(group.get("hooks"), list):
                    commands.extend(
                        entry.get("command")
                        for entry in group["hooks"]
                        if isinstance(entry, dict)
                    )
        found = [command for command in commands
                 if isinstance(command, str) and "xemnas-mcp" in command
                 and f"hook {subcommand}" in command]
        if not found or not Path(executable_of(found[0])).is_file():
            return False
    return True


def last_apps_commit(repo):
    """Unix seconds of the last commit touching `apps/`, or None."""
    if repo is None:
        return None
    try:
        output = subprocess.check_output(
            ["git", "-C", str(repo), "log", "-1", "--format=%ct", "--", "apps"],
            text=True, stderr=subprocess.DEVNULL)
        return int(output.strip())
    except (OSError, subprocess.SubprocessError, ValueError):
        return None


def stale_binaries(install_dir, repo):
    """Whether an installed binary is over 7 days older than the last apps/ commit."""
    if install_dir is None:
        return False
    stamp = last_apps_commit(repo)
    if stamp is None:
        return False
    for name in ("xemnas.exe", "xemnas-mcp.exe"):
        try:
            modified = (Path(install_dir) / name).stat().st_mtime
        except OSError:
            continue
        if stamp - modified > 7 * 86_400:
            return True
    return False


def alarm_lines(days, settings, install_dir, repo):
    """Alarm sentences (counts only); empty when everything is fine."""
    found = []
    if settings is not None and not hooks_installed(settings):
        found.append("hooks do xemnas ausentes ou apontando para um executável inexistente")
    if stale_binaries(install_dir, repo):
        found.append("binários instalados há mais de 7 dias que o último commit de apps/")
    low = [day for day, data in days.items()
           if data["sessions"] and data["hook_sessions"] < data["sessions"] * 0.5]
    if low:
        found.append(f"{len(low)} dia(s) com cobertura abaixo de 50%")
    return found


def oldest_pending(files, tz):
    """Local date of the oldest pending capture: `observed_at`, else the file mtime."""
    dates = []
    for path in files:
        stamp = read_json(path).get("observed_at")
        day = day_of(stamp, tz) if isinstance(stamp, str) else None
        if day is None:
            day = mtime_day(path, tz)
            if day is None:
                continue
        dates.append(day)
    return min(dates) if dates else None


def outbox_line(outbox, tz):
    """One summary line of the outbox right now, or None when there is no outbox."""
    if not Path(outbox).is_dir():
        return None
    pending = outbox_files(outbox, "pending")
    codes = defaultdict(int)
    for path in outbox_files(outbox, "rejected"):
        code = read_json(path).get("code")
        codes[code if isinstance(code, str) and code else "desconhecido"] += 1
    oldest = oldest_pending(pending, tz)
    since = f" (mais antiga de {oldest})" if oldest else ""
    reasons = ", ".join(f"{code}={n}" for code, n in sorted(codes.items())) or "nenhuma"
    rejected = sum(codes.values())
    return (f"Outbox agora: {len(pending)} pendentes{since} e {rejected} rejeitadas "
            f"por motivo: {reasons}.{quarantine_text(outbox)}")


def quarantine_text(outbox):
    """` Aguardando registro: N capturas em M pasta(s).` from the index, or ''.

    Counts only: the versioned diary must not carry folder names. The app keeps
    the captures intact until the folder is registered."""
    index = read_json(Path(outbox, "unregistered", "index.json"))
    counts = defaultdict(int)
    for entry in index.values():
        root = entry.get("root") if isinstance(entry, dict) else None
        if isinstance(root, str) and root:
            counts[root.replace(chr(92), "/").rstrip("/").rsplit("/", 1)[-1] or root] += 1
    if not counts:
        return ""
    return f" Aguardando registro: {sum(counts.values())} capturas em {len(counts)} pasta(s)."


def render(db, tz, now, outbox=None, projects=None, checkpoints=None,
           settings=None, install_dir=None, repo=None, events=None):
    days, lists = collect(db, tz)
    if outbox is not None:
        count_rejected(outbox, tz, days)
    showing_coverage = projects is not None or checkpoints is not None
    excluded_sessions = set()
    if showing_coverage:
        excluded_sessions = coverage_days(projects, checkpoints, tz, days)
    has_mcp = has_table(db, "agent_queries")
    # A day exists only when something happened in it.
    active = sorted(day for day, data in days.items() if any(data.values()))
    rows = []
    totals = defaultdict(int)
    all_latency, all_review = [], []
    for day in active:
        data, series = days[day], lists[day]
        decided = data["accepted"] + data["dismissed"]
        noise = f"{data['dismissed'] / decided:.0%}" if decided else DASH
        row = [
            day, data["captures"], data["created"], data["accepted"], data["dismissed"], noise,
            data["auto"], data["undone"], spread(series["latency"]), spread(series["review"]),
            data["injections"], data["tokens"], data["omitted"],
            data["mcp"] if has_mcp else DASH, data["mcp_answered"] if has_mcp else DASH,
            data["rejected"], data["lost"],
        ]
        rows.append(row + coverage_cells(showing_coverage, data))
        for key, value in data.items():
            totals[key] += value
        all_latency += series["latency"]
        all_review += series["review"]

    decided = totals["accepted"] + totals["dismissed"]
    noise = f"{totals['dismissed'] / decided:.0%}" if decided else DASH
    total_row = [
        f"**Total ({len(active)} dia{'s' if len(active) != 1 else ''})**", totals["captures"], totals["created"],
        totals["accepted"], totals["dismissed"], noise, totals["auto"], totals["undone"],
        spread(all_latency), spread(all_review), totals["injections"], totals["tokens"],
        totals["omitted"], totals["mcp"] if has_mcp else DASH,
        totals["mcp_answered"] if has_mcp else DASH, totals["rejected"], totals["lost"],
    ]
    total_row += coverage_cells(showing_coverage, totals)
    lines = [START, "", "| " + " | ".join(HEADER) + " |", "|" + " --- |" * len(HEADER)]
    for row in rows + ([total_row] if rows else []):
        lines.append("| " + " | ".join(str(cell) for cell in row) + " |")
    if not rows:
        lines.append("| " + " | ".join([DASH] * len(HEADER)) + " |")
    summary = outbox_line(outbox, tz) if outbox is not None else None
    if summary:
        lines += ["", summary]
    since = iso_since(now)
    if events is not None and Path(events).is_dir():
        prompt, prompt_ms, stop = hook_totals(events, since[:10])
        p95 = f"{percentile(prompt_ms, 0.95)} ms" if prompt_ms else DASH
        lines += [
            "",
            "Hook prompt: injetou={}, vazio={}, app fechado={}, timeout={}, "
            "erro={}; ms p95={}.".format(
                prompt["injected"],
                prompt["empty"],
                prompt["app_closed"],
                prompt["timeout"],
                prompt["error"],
                p95,
            ),
            "Hook stop: sent={}, queued={}, parked={}, refused={}, "
            "input_error={}, checkpoint_error={}, failed={}.".format(
                stop["sent"],
                stop["queued"],
                stop["parked"],
                stop["refused"],
                stop["input_error"],
                stop["checkpoint_error"],
                stop["failed"],
            ),
        ]
    requests, omitted = request_totals(db, since)
    if requests:
        lines += [
            "",
            "Pedidos de contexto: injetados={}, sem correspondência={}, "
            "já entregues={}, desligado={}, não registrado={}; omitidos: "
            "orçamento={}, já entregues={}.".format(
                requests["injected"],
                requests["no_match"],
                requests["all_delivered"],
                requests["disabled"],
                requests["unregistered"],
                omitted[0],
                omitted[1],
            ),
        ]
    lookups = decision_lookups_after_injection(db, since)
    if lookups and lookups[1]:
        lines += ["", f"MCP: get_decision após injeção: {lookups[0]} de {lookups[1]}."]
    if projects is not None and outbox is not None:
        lines += [
            "",
            readiness_sentence(
                readiness(db, now, outbox, days, events, excluded_sessions)
            ),
        ]
    alarms = alarm_lines(days, settings, install_dir, repo)
    if alarms:
        lines += ["", "**Alarme:** " + "; ".join(alarms) + "."]
    lines += ["", f"Atualizado em {now.strftime('%Y-%m-%d %H:%M')} (hora local).", "", END]
    return "\n".join(lines)


def iso_since(now, days=7):
    """UTC cutoff `days` before `now`, in the RFC 3339 shape the tables store."""
    return (now - timedelta(days=days)).astimezone(timezone.utc).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )


def hook_totals(events, since_day):
    """Prompt and stop counters from the event files of the last `days`."""
    prompt = defaultdict(int)
    prompt_ms = []
    stop = defaultdict(int)
    if events is None or not Path(events).is_dir():
        return prompt, prompt_ms, stop
    for path in sorted(Path(events).glob("*.jsonl")):
        if path.stem < since_day:
            continue
        try:
            text = path.read_text(encoding="utf-8-sig")
        except OSError:
            continue
        for line in text.splitlines():
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if not isinstance(event, dict):
                continue
            outcome = event.get("o")
            if not isinstance(outcome, str):
                continue
            if event.get("h") == "prompt":
                prompt[outcome] += 1
                if isinstance(event.get("ms"), int):
                    prompt_ms.append(event["ms"])
            elif event.get("h") == "stop":
                count = event.get("n")
                stop[outcome] += count if isinstance(count, int) else 1
    return prompt, prompt_ms, stop


def request_totals(db, since):
    """Context requests by outcome, with the two omission sums."""
    totals = defaultdict(int)
    omitted = [0, 0]
    if not has_table(db, "context_requests"):
        return totals, omitted
    rows = db.execute(
        "SELECT outcome, COUNT(*), COALESCE(SUM(omitted_budget), 0), "
        "COALESCE(SUM(omitted_delivered), 0) FROM context_requests "
        "WHERE created_at >= ? GROUP BY outcome",
        (since,),
    )
    for outcome, count, budget, delivered in rows:
        totals[outcome] = count
        omitted[0] += budget
        omitted[1] += delivered
    return totals, omitted


def decision_lookups_after_injection(db, since):
    """`(after, total)` of answered decision lookups, or None without the column."""
    if not has_table(db, "agent_queries"):
        return None
    columns = {row[1] for row in db.execute("PRAGMA table_info(agent_queries)")}
    if "injected_before" not in columns:
        return None
    total = db.execute(
        "SELECT COUNT(*) FROM agent_queries WHERE tool = 'decision' "
        "AND outcome = 'answered' AND created_at >= ? AND injected_before IS NOT NULL",
        (since,),
    ).fetchone()[0]
    after = db.execute(
        "SELECT COUNT(*) FROM agent_queries WHERE tool = 'decision' "
        "AND outcome = 'answered' AND created_at >= ? AND injected_before = 1",
        (since,),
    ).fetchone()[0]
    return after, total


def refused_in_window(outbox, since):
    """Intact envelopes the app refused inside the window (count only)."""
    if outbox is None:
        return 0
    stamp = parse(since)
    cutoff = stamp.timestamp() if stamp else 0
    count = 0
    for path in outbox_files(outbox, "refused"):
        if path.name.endswith(".diag.json"):
            continue
        try:
            if path.stat().st_mtime >= cutoff:
                count += 1
        except OSError:
            continue
    return count


def readiness(db, now, outbox, days, events, excluded_sessions=None):
    """The 7-day readiness numbers of the core track (counts only)."""
    since = iso_since(now)
    since_day = since[:10]
    accepted = db.execute(
        "SELECT COUNT(*) FROM capture_receipts WHERE received_at >= ?", (since,)
    ).fetchone()[0]
    rejected = defaultdict(int)
    if outbox is not None:
        for path in outbox_files(outbox, "rejected"):
            body = read_json(path)
            stamp = body.get("rejected_at")
            if isinstance(stamp, str) and stamp >= since:
                code = body.get("code")
                rejected[code if isinstance(code, str) else "desconhecido"] += 1
    refused = refused_in_window(outbox, since)
    _, _, stop = hook_totals(events, since_day)
    failed = stop.get("failed", 0)
    lost = sum(count for code, count in rejected.items() if code != "project_not_registered")
    denominator = accepted + lost + refused + failed
    recent = [data for day, data in days.items() if day >= since_day]
    sessions = sum(data["sessions"] for data in recent)
    hooked = sum(data["hook_sessions"] for data in recent)
    injected = 0
    if has_table(db, "context_injections"):
        columns = {row[1] for row in db.execute("PRAGMA table_info(context_injections)")}
        if "session_id" in columns:
            excluded = excluded_sessions or set()
            sessions_with_injection = {
                row[0]
                for row in db.execute(
                    "SELECT DISTINCT session_id FROM context_injections "
                    "WHERE created_at >= ?",
                    (since,),
                )
            }
            injected = len(sessions_with_injection - excluded)
    return {
        "acceptance": accepted / denominator if denominator else None,
        "losses": lost + failed,
        "coverage": min(hooked / sessions, 1.0) if sessions else None,
        "injection": injected / hooked if hooked else None,
    }


def readiness_sentence(values):
    """One line: the numbers against the targets, counts only."""
    def percent(value):
        return f"{value:.0%}" if value is not None else DASH

    return (
        "**Critério de pronto (últimos 7 dias):** "
        f"aceitação {percent(values['acceptance'])} (meta ≥95%); "
        f"perdas {values['losses']} (meta 0); "
        f"cobertura de sessões {percent(values['coverage'])} (meta ≥95%); "
        f"injeção em {percent(values['injection'])} das sessões vistas (meta ≥80%)."
    )


def settings_path(home):
    """Claude Code settings: `CLAUDE_CONFIG_DIR`, else `~/.claude/settings.json`."""
    config = os.environ.get("CLAUDE_CONFIG_DIR")
    if config:
        return Path(config) / "settings.json"
    return Path(home) / ".claude" / "settings.json"


def open_readonly(path):
    return sqlite3.connect(f"file:{Path(path).resolve().as_posix()}?mode=ro", uri=True)


def replace_block(text, block):
    start, end = text.find(START), text.find(END)
    if start < 0 or end < start:
        raise ValueError(f"marcadores {START} e {END} não encontrados no documento")
    return text[:start] + block + text[end + len(END):]


def write_doc(doc, block):
    raw = Path(doc).read_bytes().decode("utf-8-sig")
    newline = "\r\n" if "\r\n" in raw else "\n"
    text = replace_block(raw.replace("\r\n", "\n"), block)
    Path(doc).write_bytes(text.replace("\n", newline).encode("utf-8"))


def main(argv=None):
    parser = argparse.ArgumentParser(description="Preenche o diário de dogfood.")
    parser.add_argument("--write", action="store_true", help="atualiza o documento")
    parser.add_argument("--db", type=Path, default=None)
    parser.add_argument("--doc", type=Path, default=DEFAULT_DOC)
    parser.add_argument("--outbox", type=Path, default=None)
    parser.add_argument("--claude-projects", type=Path, default=None)
    parser.add_argument("--checkpoints", type=Path, default=None)
    parser.add_argument("--settings", type=Path, default=None)
    parser.add_argument("--install-dir", type=Path, default=None)
    parser.add_argument("--repo", type=Path, default=None)
    args = parser.parse_args(argv)
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")

    db_path = args.db or default_db()
    if not db_path.is_file():
        print(f"Banco não encontrado: {db_path}", file=sys.stderr)
        return 2
    if args.write:
        try:
            replace_block(args.doc.read_text(encoding="utf-8-sig"), "")
        except (OSError, ValueError) as error:
            print(f"Documento inválido: {error}", file=sys.stderr)
            return 2

    outbox = args.outbox or db_path.parent.parent / "outbox"
    home = Path(os.environ.get("USERPROFILE") or os.path.expanduser("~"))
    data_dir = db_path.parent.parent
    projects = args.claude_projects or home / ".claude" / "projects"
    checkpoints = args.checkpoints or data_dir / "adapter" / "claude-code"
    events = data_dir / "adapter" / "claude-code" / "events"
    settings = args.settings or settings_path(home)
    install_dir = args.install_dir or home / ".xemnas" / "bin"
    repo = args.repo or Path(__file__).resolve().parent.parent
    now = datetime.now().astimezone()
    try:
        db = open_readonly(db_path)
        try:
            block = render(db, now.tzinfo, now, outbox, projects, checkpoints,
                           settings, install_dir, repo, events)
        finally:
            db.close()
    except sqlite3.Error as error:
        print(f"Não foi possível ler o banco: {error}", file=sys.stderr)
        return 2

    if args.write:
        write_doc(args.doc, block)
        print(f"Atualizado: {args.doc}")
    else:
        print(block)
    return 0


if __name__ == "__main__":
    sys.exit(main())
