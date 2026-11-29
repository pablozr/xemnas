import importlib.util
from datetime import datetime, timedelta, timezone
from pathlib import Path
import json
import os
import sqlite3
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "dogfood_report", Path(__file__).with_name("dogfood-report.py")
)
report = importlib.util.module_from_spec(spec)
spec.loader.exec_module(report)

TZ = timezone(timedelta(hours=-3))
NOW = datetime(2026, 10, 7, 12, 0, tzinfo=TZ)
SECRET = "SEGREDO-pergunta-privada"

SCHEMA = """
CREATE TABLE capture_receipts (capture_id TEXT, received_at TEXT);
CREATE TABLE decision_candidates (
    id TEXT, capture_id TEXT, status TEXT, created_at TEXT, updated_at TEXT, question TEXT);
CREATE TABLE engineering_decisions (candidate_id TEXT, confirmed_at TEXT);
CREATE TABLE auto_reviews (verdict TEXT, created_at TEXT, undone_at TEXT);
CREATE TABLE context_injections (created_at TEXT, tokens INTEGER, omitted INTEGER);
CREATE TABLE jobs (state TEXT, updated_at TEXT);
CREATE TABLE assessments (outcome TEXT, finished_at TEXT);
"""


def make_db(path, with_queries=False):
    db = sqlite3.connect(path)
    db.executescript(SCHEMA)
    db.executemany("INSERT INTO capture_receipts VALUES (?, ?)", [
        # 01:00 UTC on the 6th is still the 5th in UTC-3.
        ("c1", "2026-10-06T01:00:00Z"),
        ("c2", "2026-10-06T12:00:00Z"),
    ])
    db.executemany("INSERT INTO decision_candidates VALUES (?, ?, ?, ?, ?, ?)", [
        ("k1", "c1", "accepted", "2026-10-06T01:00:10Z", "2026-10-06T12:00:00Z", SECRET),
        ("k2", "c2", "dismissed", "2026-10-06T12:00:30Z", "2026-10-06T12:10:00Z", SECRET),
    ])
    db.execute("INSERT INTO engineering_decisions VALUES ('k1', '2026-10-06T01:01:10Z')")
    db.execute("INSERT INTO auto_reviews VALUES ('accepted', '2026-10-06T13:00:00Z', "
               "'2026-10-06T14:00:00Z')")
    db.execute("INSERT INTO context_injections VALUES ('2026-10-06T13:00:00Z', 300, 4)")
    db.execute("INSERT INTO jobs VALUES ('failed', '2026-10-06T13:00:00Z')")
    db.execute("INSERT INTO assessments VALUES ('skipped', '2026-10-06T13:00:00Z')")
    if with_queries:
        db.execute("CREATE TABLE agent_queries (project_id TEXT, tool TEXT, outcome TEXT, "
                   "chars INTEGER, created_at TEXT)")
        db.executemany("INSERT INTO agent_queries VALUES ('p', 'search', ?, 10, "
                       "'2026-10-06T13:00:00Z')", [("answered",), ("empty",)])
    db.commit()
    return db


def make_outbox(root):
    """Two rejections on the 5th (UTC-3), one on the 6th, one broken, two pending."""
    outbox = root / "outbox"
    for folder in ("pending", "rejected"):
        (outbox / folder).mkdir(parents=True)

    def rejected(name, code, stamp):
        body = {"filename": name, "code": code, "detail": SECRET, "rejected_at": stamp}
        (outbox / "rejected" / name).write_text(json.dumps(body), encoding="utf-8")

    rejected("a.json", "project_not_registered", "2026-10-06T01:00:00Z")
    rejected("b.json", "project_not_registered", "2026-10-06T02:00:00Z")
    rejected("c.json", "other", "2026-10-06T12:00:00Z")
    (outbox / "rejected" / "broken.json").write_text("{nao e json", encoding="utf-8")
    (outbox / "rejected" / "note.txt").write_text("ignorado", encoding="utf-8")
    (outbox / "pending" / "p1.json").write_text(
        json.dumps({"observed_at": "2026-10-04T15:00:00Z"}), encoding="utf-8")
    (outbox / "pending" / "p2.json").write_text(
        json.dumps({"observed_at": "2026-10-06T15:00:00Z"}), encoding="utf-8")
    return outbox


def rows_of(block):
    return [line.split(" | ") for line in block.splitlines() if line.startswith("| 2026")]


class DogfoodReportTests(unittest.TestCase):
    def isolated_inputs(self, root):
        """Empty coverage/alarm inputs, so main() never reads the real machine."""
        return [
            "--claude-projects", str(root / "no-projects"),
            "--checkpoints", str(root / "no-checkpoints"),
            "--settings", str(root / "settings.json"),
            "--install-dir", str(root / "bin"),
            "--repo", str(root),
        ]

    def test_percentile_matches_diagnostics_rule(self):
        self.assertEqual(report.percentile([10, 20, 30, 40, 50], 0.5), 30)
        self.assertEqual(report.percentile([10, 20, 30, 40, 50], 0.95), 50)
        self.assertEqual(report.percentile([1, 2], 0.5), 2)

    def test_aggregates_by_local_day_without_agent_queries(self):
        with tempfile.TemporaryDirectory() as directory:
            db = make_db(Path(directory) / "app.db")
            block = report.render(db, TZ, NOW)
            db.close()
            rows = rows_of(block)
            self.assertEqual([row[0].lstrip("| ") for row in rows], ["2026-10-05", "2026-10-06"])
            first, second = rows
            self.assertEqual(first[1:4], ["1", "1", "0"])  # capture, candidate, confirmed (decided on the 6th)
            self.assertEqual(first[8], "10 s / 10 s")  # latency
            self.assertEqual(first[9], "1.0 min / 1.0 min")  # review
            self.assertEqual(second[1:6], ["1", "1", "1", "1", "50%"])
            self.assertEqual(second[6:8], ["1", "1"])  # auto resolved, undone
            self.assertEqual(second[10:13], ["1", "300", "4"])
            self.assertEqual(second[13:15], ["—", "—"])
            self.assertEqual(second[15], "0")  # rejected, no outbox given
            self.assertEqual(second[16].rstrip(" |"), "1")  # failed job only
            self.assertIn("Atualizado em 2026-10-07 12:00", block)

    def test_agent_queries_when_present(self):
        with tempfile.TemporaryDirectory() as directory:
            db = make_db(Path(directory) / "app.db", with_queries=True)
            rows = rows_of(report.render(db, TZ, NOW))
            db.close()
            self.assertEqual(rows[1][13:15], ["2", "1"])

    def test_no_candidate_text_leaks(self):
        with tempfile.TemporaryDirectory() as directory:
            db = make_db(Path(directory) / "app.db", with_queries=True)
            output = report.render(db, TZ, NOW)
            db.close()
            self.assertNotIn(SECRET, output)

    def test_rejected_per_day_and_outbox_line(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = make_db(root / "app.db")
            block = report.render(db, TZ, NOW, make_outbox(root))
            db.close()
            first, second = rows_of(block)
            self.assertEqual(first[15], "2")
            self.assertEqual(second[15], "1")
            self.assertIn("| 3 | 1 |", block.split("**Total")[1])
            self.assertIn("Outbox agora: 2 pendentes (mais antiga de 2026-10-04) e 4 rejeitadas "
                          "por motivo: desconhecido=1, other=1, project_not_registered=2.", block)
            self.assertLess(block.index("Outbox agora"), block.index("Atualizado em"))
            self.assertNotIn(SECRET, block)

    def test_quarantine_is_counted_without_folder_names(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = make_db(root / "app.db")
            outbox = make_outbox(root)
            (outbox / "unregistered").mkdir()
            index = {f"{n}.json": {"root": "C:/work/alpha", "at": 1} for n in range(3)}
            index["x.json"] = {"root": "C:/work/beta/", "at": 1}
            (outbox / "unregistered" / "index.json").write_text(json.dumps(index), encoding="utf-8")
            block = report.render(db, TZ, NOW, outbox)
            db.close()
            self.assertIn("Aguardando registro: 4 capturas em 2 pasta(s).", block)
            self.assertNotIn("alpha", block)
            self.assertNotIn("beta", block)
            self.assertNotIn("C:/work", block)

    def test_missing_outbox_is_omitted(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = make_db(root / "app.db")
            block = report.render(db, TZ, NOW, root / "outbox")
            db.close()
            self.assertNotIn("Outbox agora", block)
            self.assertEqual(rows_of(block)[1][15], "0")

    def test_broken_pending_falls_back_to_mtime(self):
        with tempfile.TemporaryDirectory() as directory:
            outbox = Path(directory) / "outbox"
            (outbox / "pending").mkdir(parents=True)
            broken = outbox / "pending" / "x.json"
            broken.write_text("{", encoding="utf-8")
            stamp = datetime(2026, 10, 3, 12, 0, tzinfo=TZ).timestamp()
            os.utime(broken, (stamp, stamp))
            self.assertEqual(report.outbox_line(outbox, TZ),
                             "Outbox agora: 1 pendentes (mais antiga de 2026-10-03) e 0 "
                             "rejeitadas por motivo: nenhuma.")

    def test_default_outbox_is_sibling_of_state(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "state").mkdir()
            make_db(root / "state" / "app.db").close()
            make_outbox(root)
            doc = root / "log.md"
            doc.write_text(f"{report.START}\n{report.END}\n", encoding="utf-8")
            self.assertEqual(report.main(["--write", "--db", str(root / "state" / "app.db"),
                                          "--doc", str(doc),
                                          *self.isolated_inputs(root)]), 0)
            self.assertIn("Outbox agora: 2 pendentes", doc.read_text(encoding="utf-8"))

    def test_write_is_idempotent_and_keeps_line_endings(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            make_db(root / "app.db").close()
            doc = root / "log.md"
            doc.write_bytes(f"# T\r\n\r\n{report.START}\r\n{report.END}\r\n\r\nmanual\r\n"
                            .encode("utf-8"))
            args = ["--write", "--db", str(root / "app.db"), "--doc", str(doc),
                    *self.isolated_inputs(root)]
            self.assertEqual(report.main(args), 0)
            once = doc.read_bytes()
            self.assertEqual(report.main(args), 0)
            strip = lambda data: [line for line in data.split(b"\r\n")
                                  if not line.startswith(b"Atualizado")]
            self.assertEqual(strip(once), strip(doc.read_bytes()))
            self.assertNotIn(b"\n", once.replace(b"\r\n", b""))
            self.assertFalse(once.startswith(b"\xef\xbb\xbf"))
            self.assertTrue(once.endswith(b"\r\n\r\nmanual\r\n"))

    def test_a_day_with_sessions_and_no_capture_appears_with_zero_coverage(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = sqlite3.connect(root / "app.db")
            db.executescript(SCHEMA)
            db.commit()
            projects = root / "projects"
            transcript = projects / "C--x" / "a.jsonl"
            transcript.parent.mkdir(parents=True)
            transcript.write_text("{}", encoding="utf-8")
            stamp = NOW.timestamp()
            os.utime(transcript, (stamp, stamp))
            subagent = projects / "C--x" / "subagents" / "ignored.jsonl"
            subagent.parent.mkdir(parents=True)
            subagent.write_text("{}", encoding="utf-8")
            os.utime(subagent, (stamp, stamp))

            block = report.render(db, TZ, NOW, projects=projects,
                                  checkpoints=root / "checkpoints")
            db.close()
            rows = rows_of(block)
            self.assertEqual([row[0].lstrip("| ") for row in rows], ["2026-10-07"])
            self.assertEqual(rows[0][1], "0", "the day has no capture")
            self.assertEqual([cell.rstrip(" |") for cell in rows[0][-3:]], ["1", "0", "0%"])
            self.assertIn("**Alarme:**", block)
            self.assertIn("1 dia(s) com cobertura abaixo de 50%", block)
            self.assertNotIn("a.jsonl", block)
            self.assertNotIn(str(root), block)

    def test_full_coverage_is_quiet(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = sqlite3.connect(root / "app.db")
            db.executescript(SCHEMA)
            db.commit()
            projects = root / "projects"
            transcript = projects / "C--x" / "a.jsonl"
            transcript.parent.mkdir(parents=True)
            transcript.write_text("{}", encoding="utf-8")
            checkpoint = root / "checkpoints" / "a.json"
            checkpoint.parent.mkdir(parents=True)
            checkpoint.write_text("{}", encoding="utf-8")
            stamp = NOW.timestamp()
            os.utime(transcript, (stamp, stamp))
            os.utime(checkpoint, (stamp, stamp))

            block = report.render(db, TZ, NOW, projects=projects, checkpoints=root / "checkpoints")
            db.close()
            self.assertEqual(
                [cell.rstrip(" |") for cell in rows_of(block)[0][-3:]],
                ["1", "1", "100%"],
            )
            self.assertNotIn("**Alarme:**", block)

    def test_a_checkpoint_without_a_transcript_that_day_cannot_inflate_coverage(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = sqlite3.connect(root / "app.db")
            db.executescript(SCHEMA)
            db.commit()
            projects = root / "projects"
            transcript = projects / "C--x" / "a.jsonl"
            transcript.parent.mkdir(parents=True)
            transcript.write_text("{}", encoding="utf-8")
            checkpoints = root / "checkpoints"
            checkpoints.mkdir()
            stamp = NOW.timestamp()
            os.utime(transcript, (stamp, stamp))
            for name in ("a.json", "b.json"):
                checkpoint = checkpoints / name
                checkpoint.write_text("{}", encoding="utf-8")
                os.utime(checkpoint, (stamp, stamp))

            block = report.render(db, TZ, NOW, projects=projects, checkpoints=checkpoints)
            db.close()
            self.assertEqual(
                [cell.rstrip(" |") for cell in rows_of(block)[0][-3:]],
                ["1", "1", "100%"],
                "only the checkpoint of the same session counts",
            )

    def test_agent_and_temp_sessions_leave_the_denominator(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db = sqlite3.connect(root / "app.db")
            db.executescript(SCHEMA)
            db.commit()
            projects = root / "projects"
            stamp = NOW.timestamp()
            for folder, name, cwd in (
                ("C--x", "real", "C:/Users/Pablo/project"),
                ("C--agent", "agent", "C:\\Users\\Pablo\\OpenBot\\Agents\\agent-1"),
            ):
                transcript = projects / folder / f"{name}.jsonl"
                transcript.parent.mkdir(parents=True, exist_ok=True)
                transcript.write_text(
                    json.dumps({"sessionId": name, "cwd": cwd}), encoding="utf-8"
                )
                os.utime(transcript, (stamp, stamp))
            checkpoints = root / "checkpoints"
            checkpoints.mkdir()
            for name in ("real", "agent"):
                checkpoint = checkpoints / f"{name}.json"
                checkpoint.write_text("{}", encoding="utf-8")
                os.utime(checkpoint, (stamp, stamp))

            block = report.render(db, TZ, NOW, projects=projects, checkpoints=checkpoints)
            db.close()
            self.assertEqual(
                [cell.rstrip(" |") for cell in rows_of(block)[0][-3:]],
                ["1", "1", "100%"],
                "the agent session is not in the denominator",
            )

    def test_hooks_installed_needs_the_three_commands_and_the_executable(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            exe = root / "xemnas-mcp.exe"
            exe.write_bytes(b"x")

            def settings_with(missing=None):
                hooks = {}
                for event, subcommand in report.HOOKS:
                    if subcommand == missing:
                        continue
                    command = f"{exe.as_posix()} hook {subcommand}"
                    hooks[event] = [
                        {"hooks": [{"type": "command", "command": command, "timeout": 5}]}
                    ]
                path = root / "settings.json"
                path.write_text(json.dumps({"hooks": hooks}), encoding="utf-8")
                return path

            self.assertTrue(report.hooks_installed(settings_with()))
            self.assertFalse(report.hooks_installed(settings_with("stop")))
            exe.unlink()
            self.assertFalse(report.hooks_installed(settings_with()))

    def test_core_track_lines_and_the_readiness_block(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            db_path = root / "app.db"
            db = sqlite3.connect(db_path)
            db.executescript(SCHEMA)
            db.execute("ALTER TABLE context_injections ADD COLUMN session_id TEXT")
            stamp = "2026-10-06T12:00:00Z"
            db.executemany(
                "INSERT INTO capture_receipts VALUES (?, ?)",
                [(f"c{n}", stamp) for n in range(9)],
            )
            db.execute(
                "CREATE TABLE context_requests (id INTEGER PRIMARY KEY, created_at TEXT, "
                "project_id TEXT, outcome TEXT, considered INTEGER, omitted_budget INTEGER, "
                "omitted_delivered INTEGER, tokens INTEGER, ms INTEGER)"
            )
            db.executemany(
                "INSERT INTO context_requests (created_at, project_id, outcome, "
                "considered, omitted_budget, omitted_delivered, tokens, ms) "
                "VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                [
                    (stamp, "p1", "injected", 3, 1, 0, 100, 5),
                    (stamp, "p1", "injected", 2, 0, 1, 80, 4),
                    (stamp, "p1", "no_match", 0, 0, 0, 0, 1),
                ],
            )
            db.execute(
                "CREATE TABLE agent_queries (project_id TEXT, tool TEXT, outcome TEXT, "
                "chars INTEGER, created_at TEXT, injected_before INTEGER)"
            )
            db.executemany(
                "INSERT INTO agent_queries VALUES ('p1', 'decision', 'answered', 10, ?, ?)",
                [(stamp, 1), (stamp, 0)],
            )
            db.executemany(
                "INSERT INTO context_injections VALUES (?, ?, ?, ?)",
                [(stamp, 100, 0, "s1"), (stamp, 100, 0, "s2")],
            )
            db.commit()
            db.close()

            outbox = root / "outbox"
            (outbox / "pending").mkdir(parents=True)
            (outbox / "rejected").mkdir()
            (outbox / "rejected" / "d.json").write_text(
                json.dumps({"filename": "d.json", "code": "invalid_fingerprint",
                            "rejected_at": stamp}),
                encoding="utf-8",
            )
            projects = root / "projects"
            checkpoints = root / "checkpoints"
            moment = (NOW - timedelta(days=1)).timestamp()
            for index in range(2):
                transcript = projects / "C--x" / f"t{index}.jsonl"
                transcript.parent.mkdir(parents=True, exist_ok=True)
                transcript.write_text("{}", encoding="utf-8")
                os.utime(transcript, (moment, moment))
                checkpoint = checkpoints / f"t{index}.json"
                checkpoint.parent.mkdir(parents=True, exist_ok=True)
                checkpoint.write_text("{}", encoding="utf-8")
                os.utime(checkpoint, (moment, moment))
            events = root / "events"
            events.mkdir()
            lines = [
                {"h": "prompt", "o": "injected", "ms": 10},
                {"h": "prompt", "o": "empty", "ms": 5},
                {"h": "prompt", "o": "app_closed", "ms": 2},
                {"h": "prompt", "o": "timeout", "ms": 300},
                {"h": "stop", "o": "sent", "n": 9},
                {"h": "stop", "o": "refused", "n": 1},
                {"h": "stop", "o": "failed", "n": 1},
            ]
            (events / "2026-10-06.jsonl").write_text(
                "\n".join(json.dumps(line) for line in lines) + "\n", encoding="utf-8"
            )

            db = sqlite3.connect(db_path)
            block = report.render(
                db, TZ, NOW, outbox, projects, checkpoints, events=events
            )
            db.close()
            self.assertIn(
                "Hook prompt: injetou=1, vazio=1, app fechado=1, timeout=1, erro=0; "
                "ms p95=300 ms.",
                block,
            )
            self.assertIn(
                "Hook stop: sent=9, queued=0, parked=0, refused=1, "
                "input_error=0, checkpoint_error=0, failed=1.",
                block,
            )
            self.assertIn(
                "Pedidos de contexto: injetados=2, sem correspondência=1, "
                "já entregues=0, desligado=0, não registrado=0; omitidos: "
                "orçamento=1, já entregues=1.",
                block,
            )
            self.assertIn("MCP: get_decision após injeção: 1 de 2.", block)
            self.assertIn("**Critério de pronto (últimos 7 dias):**", block)
            self.assertIn("aceitação 82%", block)  # 9 / (9 + 1 + 0 + 1)
            self.assertIn("perdas 2", block)
            self.assertIn("cobertura de sessões 100%", block)
            self.assertIn("injeção em 100%", block)
            self.assertNotIn(str(root), block)

    def test_missing_db_or_markers_do_not_touch_the_doc(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            doc = root / "log.md"
            doc.write_text("sem marcadores\n", encoding="utf-8")
            self.assertEqual(report.main(["--write", "--db", str(root / "x.db"),
                                          "--doc", str(doc)]), 2)
            make_db(root / "app.db").close()
            self.assertEqual(report.main(["--write", "--db", str(root / "app.db"),
                                          "--doc", str(doc)]), 2)
            self.assertEqual(doc.read_text(encoding="utf-8"), "sem marcadores\n")


if __name__ == "__main__":
    unittest.main()
