"""Exporta o conjunto ouro do E1 (extração) a partir do banco do xemnas.

Lê o banco só para leitura (`?mode=ro`), nunca escreve nele. Grava em
`%LOCALAPPDATA%\xemnas\evals\e1` (ou `XEMNAS_EVALS_DIR`, com `XEMNAS_EVAL_DIR`
como apelido), recusando-se a sobrescrever a pasta sem `--force`. Só números e
projetos como P01 vão para o manifesto; o conteúdo fica na pasta local.

    python tools/evals/export_e1.py [--db PATH] [--audit PATH] [--dir PATH]
                                    [--n 80] [--seed 20261128] [--force]
"""
import argparse
import json
import os
import random
import sqlite3
import sys
from collections import defaultdict
from datetime import datetime, timezone

SEED = 20261128
N = 80
HAIKU_START = "2026-11-28T00:00:00Z"


def default_db():
    return os.path.join(os.environ.get("LOCALAPPDATA", ""), "xemnas", "state", "app.db")


def default_dir():
    for name in ("XEMNAS_EVALS_DIR", "XEMNAS_EVAL_DIR"):
        value = os.environ.get(name)
        if value:
            return value
    return os.path.join(os.environ.get("LOCALAPPDATA", ""), "xemnas", "evals", "e1")


def default_audit(directory):
    return os.environ.get("XEMNAS_AUDIT") or os.path.join(directory, "auditoria-30.md")


def connect(path):
    return sqlite3.connect("file:" + path.replace("\\", "/") + "?mode=ro", uri=True)


def audit_item_ids(path):
    ids = []
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if line.startswith("`id ") and line.endswith("`"):
                item = line[4:-1]
                if item and item not in ids:
                    ids.append(item)
    return ids


def capture_of_item(db, item_id):
    row = db.execute(
        "SELECT capture_id FROM decision_candidates WHERE id = ?1", (item_id,)
    ).fetchone()
    if row:
        return row[0]
    row = db.execute(
        "SELECT d.capture_id FROM claim_suggestions s "
        "JOIN engineering_decisions d ON d.decision_id = s.decision_id "
        "WHERE s.suggestion_id = ?1",
        (item_id,),
    ).fetchone()
    return row[0] if row else None


def registered_projects(db):
    return {row[0]: row[1] for row in db.execute("SELECT id, location FROM projects")}


def project_of_capture(db, capture, projects):
    """The project of a capture: the candidate's, or the receipt's path."""
    row = db.execute(
        "SELECT project_id FROM decision_candidates WHERE capture_id = ?1 LIMIT 1", (capture,)
    ).fetchone()
    if row:
        return row[0]
    row = db.execute(
        "SELECT d.project_id FROM claim_suggestions s "
        "JOIN engineering_decisions d ON d.decision_id = s.decision_id "
        "WHERE d.capture_id = ?1 LIMIT 1",
        (capture,),
    ).fetchone()
    if row:
        return row[0]
    row = db.execute(
        "SELECT canonical_path FROM capture_receipts WHERE capture_id = ?1", (capture,)
    ).fetchone()
    path = (row[0] or "").lower() if row else ""
    best = None
    for project, location in projects.items():
        location = (location or "").lower()
        if location and path.startswith(location) and (best is None or len(location) > len(best[1])):
            best = (project, location)
    return best[0] if best else None


def output_captures(db, projects):
    rows = db.execute(
        "SELECT DISTINCT project_id, capture_id FROM decision_candidates"
    ).fetchall()
    return [(project, capture) for project, capture in rows if project in projects]


def era(received_at):
    return "haiku" if received_at and received_at >= HAIKU_START else "sonnet"


def received_at(db, capture):
    row = db.execute(
        "SELECT received_at FROM capture_receipts WHERE capture_id = ?1", (capture,)
    ).fetchone()
    return row[0] if row else ""


def sample(db, projects, seed, n, audit_captures):
    rng = random.Random(seed)
    output = output_captures(db, projects)
    audit = set(audit_captures)

    # Capturas com saída, por projeto e por era, fora as da auditoria.
    by_project = defaultdict(lambda: {"sonnet": [], "haiku": []})
    for project, capture in sorted(output):
        if capture in audit:
            continue
        stamp = received_at(db, capture)
        by_project[project][era(stamp)].append(capture)

    total = sum(len(v["sonnet"]) + len(v["haiku"]) for v in by_project.values())
    chosen = []
    for project, groups in sorted(by_project.items()):
        available = len(groups["sonnet"]) + len(groups["haiku"])
        quota = max(2, min(12, round(n * available / max(total, 1))))
        half = quota // 2
        rng.shuffle(groups["sonnet"])
        rng.shuffle(groups["haiku"])
        picked = groups["sonnet"][:half] + groups["haiku"][: quota - half]
        # Completa com a outra era quando ela não tem o suficiente.
        rest = [c for c in groups["sonnet"] + groups["haiku"] if c not in picked]
        rng.shuffle(rest)
        picked += rest[: max(0, quota - len(picked))]
        chosen.extend((project, capture, era(received_at(db, capture))) for capture in picked[:quota])

    # 20 sem saída: 10 barradas na triagem e 10 que passaram vazias.
    barred = [
        row[0]
        for row in db.execute(
            "SELECT DISTINCT capture_id FROM turn_triages WHERE passed = 0"
        )
        if row[0] not in audit
    ]
    passed_empty = [
        row[0]
        for row in db.execute("SELECT DISTINCT capture_id FROM turn_triages WHERE passed = 1")
        if row[0] not in audit
    ]
    produced = {capture for _, capture in output}
    passed_empty = [capture for capture in passed_empty if capture not in produced]
    rng.shuffle(barred)
    rng.shuffle(passed_empty)

    wanted = n
    picked_captures = {capture for _, capture, _ in chosen}
    no_output = []
    for capture in barred[:10] + passed_empty[:10]:
        if capture not in picked_captures:
            no_output.append(capture)
            picked_captures.add(capture)
    short = wanted - len(audit) - len(chosen) - len(no_output)
    if short > 0:
        rest = [
            (project, capture, era(received_at(db, capture)))
            for project, capture in sorted(output)
            if capture not in picked_captures
        ]
        rng.shuffle(rest)
        chosen.extend(rest[:short])
    return chosen, no_output


def project_labels(projects, captures):
    """P01, P02… na ordem dos ids; só o manifesto guarda o mapa."""
    ids = sorted({project for project, *_ in captures})
    return {project: "P{:02d}".format(at + 1) for at, project in enumerate(ids)}


def write_capture(path, db, capture, label):
    stamp = received_at(db, capture)
    artifacts = [
        {"id": row[0], "kind": row[1], "content": row[2], "metadata": row[3]}
        for row in db.execute(
            "SELECT artifact_id, kind, content, metadata FROM capture_artifacts "
            "WHERE capture_id = ?1 ORDER BY artifact_id",
            (capture,),
        )
    ]
    payload = {
        "capture_id": capture,
        "project": label,
        "received_at": stamp,
        "artifacts": artifacts,
    }
    with open(os.path.join(path, "captures", capture + ".json"), "w", encoding="utf-8") as handle:
        json.dump(payload, handle, ensure_ascii=False, indent=1)


def write_context(path, db, project, label):
    decisions = [
        {"question": row[0], "choice": row[1]}
        for row in db.execute(
            "SELECT question, choice FROM engineering_decisions "
            "WHERE project_id = ?1 AND status = 'accepted' ORDER BY confirmed_at",
            (project,),
        )
    ]
    rules = [
        {"statement": row[0]}
        for row in db.execute(
            "SELECT statement FROM context_claims WHERE project_id = ?1 ORDER BY created_at",
            (project,),
        )
    ]
    payload = {"project": label, "decisions": decisions, "rules": rules}
    with open(os.path.join(path, "context", label + ".json"), "w", encoding="utf-8") as handle:
        json.dump(payload, handle, ensure_ascii=False, indent=1)


def write_items(path, db, captures, labels):
    line = "{}\n"
    with open(os.path.join(path, "runs", "prod", "items.jsonl"), "w", encoding="utf-8") as handle:
        for project, capture, captured_era in captures:
            label = labels.get(project, project)
            for row in db.execute(
                "SELECT id, kind, question, choice, status, created_at, confidence "
                "FROM decision_candidates WHERE capture_id = ?1 ORDER BY created_at, id",
                (capture,),
            ):
                item_id, kind, question, choice, status, created_at, _ = row
                verdict = db.execute(
                    "SELECT verdict FROM auto_reviews WHERE item_kind = 'candidate' AND item_id = ?1",
                    (item_id,),
                ).fetchone()
                handle.write(
                    line.format(
                        json.dumps(
                            {
                                "item_id": item_id,
                                "capture_id": capture,
                                "project": label,
                                "kind": "candidate",
                                "text": "{} → {}".format(question or "", choice or ""),
                                "status": status,
                                "verdict": verdict[0] if verdict else None,
                                "era": captured_era,
                                "created_at": created_at,
                            },
                            ensure_ascii=False,
                        )
                    )
                )
            for row in db.execute(
                "SELECT s.suggestion_id, s.kind, s.statement, d.question "
                "FROM claim_suggestions s LEFT JOIN engineering_decisions d ON d.decision_id = s.decision_id "
                "WHERE d.capture_id = ?1 ORDER BY s.created_at, s.suggestion_id",
                (capture,),
            ):
                item_id, kind, statement, parent = row
                verdict = db.execute(
                    "SELECT verdict FROM auto_reviews WHERE item_kind = 'claim' AND item_id = ?1",
                    (item_id,),
                ).fetchone()
                handle.write(
                    line.format(
                        json.dumps(
                            {
                                "item_id": item_id,
                                "capture_id": capture,
                                "project": label,
                                "kind": "claim",
                                "text": statement,
                                "parent": parent,
                                "status": None,
                                "verdict": verdict[0] if verdict else None,
                                "era": captured_era,
                                "created_at": None,
                            },
                            ensure_ascii=False,
                        )
                    )
                )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--db", default=default_db())
    parser.add_argument("--audit", default=None)
    parser.add_argument("--dir", default=default_dir())
    parser.add_argument("--n", type=int, default=N)
    parser.add_argument("--seed", type=int, default=SEED)
    parser.add_argument("--force", action="store_true")
    parser.add_argument("--prompt-version", default=None)
    args = parser.parse_args()
    args.audit = args.audit or default_audit(args.dir)
    if not os.path.exists(args.audit):
        sys.exit("audit not found; pass --audit or set XEMNAS_AUDIT: " + args.audit)

    if os.path.isdir(args.dir) and os.listdir(args.dir) and not args.force:
        sys.exit("eval dir exists; pass --force to replace it: " + args.dir)
    os.makedirs(os.path.join(args.dir, "captures"), exist_ok=True)
    os.makedirs(os.path.join(args.dir, "context"), exist_ok=True)
    os.makedirs(os.path.join(args.dir, "runs", "prod"), exist_ok=True)

    db = connect(args.db)
    projects = registered_projects(db)
    audit_ids = audit_item_ids(args.audit)
    audit_captures = []
    for item_id in audit_ids:
        capture = capture_of_item(db, item_id)
        if capture and capture not in audit_captures:
            audit_captures.append(capture)

    chosen, no_output = sample(
        db, projects, args.seed, max(0, args.n - len(audit_captures) - 20), audit_captures
    )
    labels = project_labels(projects, chosen)
    for capture in audit_captures + no_output:
        project = project_of_capture(db, capture, projects)
        if project:
            labels.setdefault(project, "P{:02d}".format(len(labels) + 1))

    for capture in audit_captures + no_output:
        project = project_of_capture(db, capture, projects)
        write_capture(args.dir, db, capture, labels.get(project, "P??"))
    for project, capture, _ in chosen:
        write_capture(args.dir, db, capture, labels[project])

    for project in labels:
        write_context(args.dir, db, project, labels[project])
    items_captures = list(chosen)
    for capture in audit_captures + no_output:
        project = project_of_capture(db, capture, projects)
        items_captures.append(
            (labels.get(project, "P??"), capture, era(received_at(db, capture)))
        )
    write_items(args.dir, db, items_captures, labels)

    manifest = {
        "seed": args.seed,
        "exported_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "prompt_version": args.prompt_version,
        "projects": {label: project for project, label in labels.items()},
        "audit": audit_captures,
        "output": [capture for _, capture, _ in chosen],
        "no_output": no_output,
        "recall": [],
        "counts": {
            "audit": len(audit_captures),
            "output": len(chosen),
            "no_output": len(no_output),
        },
    }
    with open(os.path.join(args.dir, "manifest.json"), "w", encoding="utf-8") as handle:
        json.dump(manifest, handle, ensure_ascii=False, indent=1)
    print(
        "exported audit={} output={} no_output={} total={} dir={}".format(
            len(audit_captures), len(chosen), len(no_output), len(audit_captures) + len(chosen) + len(no_output), args.dir
        )
    )


if __name__ == "__main__":
    main()
