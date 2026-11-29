"""Lê a ficha E1 e grava `labels.jsonl` e `expected.jsonl` na pasta do ouro.

Valida os valores e lista as linhas incompletas; pode rodar com a ficha
parcial e quantas vezes quiser. Os itens vêm de `runs/prod/items.jsonl`, pelo
id que a ficha guarda num comentário invisível.

    python tools/evals/parse_ficha.py [--ficha PATH] [--dir PATH]
"""
import argparse
import json
import os
import re
import sys

COMMENT = re.compile(r"<!-- ids: (?P<ids>[^;]*); capture: (?P<capture>[^ ]+) -->")


def default_dir():
    for name in ("XEMNAS_EVALS_DIR", "XEMNAS_EVAL_DIR"):
        value = os.environ.get(name)
        if value:
            return value
    return os.path.join(os.environ.get("LOCALAPPDATA", ""), "xemnas", "evals", "e1")


def default_ficha(directory):
    return os.environ.get("XEMNAS_FICHA") or os.path.join(directory, "ficha-e1.md")


def correct(value):
    text = value.strip().lower()
    if text in ("s", "sim", "yes"):
        return "yes"
    if text in ("p", "parcial", "partial"):
        return "partial"
    if text in ("n", "não", "nao", "no"):
        return "no"
    return None


def useful(value):
    text = value.strip().lower()
    if text in ("s", "sim", "yes"):
        return True
    if text in ("n", "não", "nao", "no"):
        return False
    return None


def duplicate(value):
    original = value.strip()
    text = original.lower()
    if text in ("", "não", "nao", "no", "n"):
        return "no"
    if text in ("mãe", "mae", "parent"):
        return "parent"
    if text.startswith("outra"):
        # O número do bloco mantém a caixa (C01).
        ref = original.split(":", 1)[1].strip() if ":" in original else ""
        return "other" + (":" + ref if ref else "")
    return "invalid"


def state(value):
    text = value.strip().lower()
    if text in ("vigente", "inforce"):
        return "vigente"
    if text in ("proposta", "proposed"):
        return "proposta"
    if text in ("superada", "superseded"):
        return "superada"
    if text in ("justificativa", "rationale"):
        return "justificativa"
    return None


def override(value):
    text = value.strip().lower()
    if text in ("", "—", "-"):
        return None
    if text in ("aceitar", "accept"):
        return "accepted"
    if text in ("descartar", "discard"):
        return "discarded"
    if text in ("pessoa", "human"):
        return "needs_human"
    return "invalid"


def parse(path):
    """Returns (labels, expected, incomplete, errors)."""
    labels, expected, incomplete, errors = [], [], [], []
    ids, capture = [], None
    row_index = 0
    in_table = False
    reading_recall = False
    with open(path, encoding="utf-8") as handle:
        for number, raw in enumerate(handle, start=1):
            stripped = raw.strip()
            comment = COMMENT.search(stripped)
            if comment:
                ids = [item for item in comment.group("ids").split(",") if item]
                capture = comment.group("capture")
                row_index = 0
                in_table = False
                reading_recall = False
                continue
            if stripped.startswith("### "):
                ids, capture = [], None
                row_index = 0
                in_table = False
                reading_recall = False
                continue
            if stripped.startswith("|"):
                cells = [cell.strip() for cell in stripped.strip("|").split("|")]
                if cells and cells[0].lower() == "item":
                    in_table = True
                    continue
                if cells and cells[0] and set(cells[0]) <= set("-: "):
                    continue
                if not in_table:
                    continue
                index = row_index
                row_index += 1
                if not cells or not cells[0] or index >= len(ids):
                    errors.append("linha {}: item sem id na ficha".format(number))
                    continue
                if len(cells) < 8:
                    errors.append("linha {}: esperava 8 colunas".format(number))
                    continue
                _item, _judge, cor, use, dup, est, jui, obs = cells[:8]
                if not (cor or use or dup or est or jui or obs):
                    incomplete.append("linha {}: em branco".format(number))
                    continue
                if not cor or not use or not est:
                    incomplete.append("linha {}: faltam campos".format(number))
                    continue
                values = (correct(cor), useful(use), duplicate(dup), state(est), override(jui))
                if (
                    values[0] is None
                    or values[1] is None
                    or values[2] == "invalid"
                    or values[3] is None
                    or values[4] == "invalid"
                ):
                    errors.append("linha {}: valor inválido ({!r})".format(number, cells[2:7]))
                    continue
                if num := values[3]:
                    labels.append(
                        {
                            "item_id": ids[index],
                            "capture_id": capture,
                            "correct": values[0],
                            "useful": values[1],
                            "duplicate": values[2],
                            "state": num,
                            "judge_override": values[4],
                            "note": obs,
                            "labeler": "user",
                        }
                    )
                else:
                    incomplete.append("linha {}: faltam campos".format(number))
                continue
            if stripped.startswith("o que faltou:"):
                reading_recall = True
                continue
            if reading_recall and stripped.startswith("- "):
                text = stripped[2:].strip()
                if text and text.lower() != "nada" and capture:
                    expected.append({"capture_id": capture, "text": text})
                continue
            if stripped and reading_recall and not stripped.startswith("-"):
                reading_recall = False
    return labels, expected, incomplete, errors


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ficha", default=None)
    parser.add_argument("--dir", default=default_dir())
    args = parser.parse_args()
    args.ficha = args.ficha or default_ficha(args.dir)

    items = {}
    with open(os.path.join(args.dir, "runs", "prod", "items.jsonl"), encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                item = json.loads(line)
                items[item["item_id"]] = item

    labels, expected, incomplete, errors = parse(args.ficha)
    for label in labels:
        item = items.get(label["item_id"], {})
        label["kind"] = item.get("kind", "")
        label["text"] = item.get("text", "")

    with open(os.path.join(args.dir, "labels.jsonl"), "w", encoding="utf-8") as handle:
        for label in labels:
            handle.write(json.dumps(label, ensure_ascii=False) + "\n")
    with open(os.path.join(args.dir, "expected.jsonl"), "w", encoding="utf-8") as handle:
        for item in expected:
            handle.write(json.dumps(item, ensure_ascii=False) + "\n")

    for line in incomplete:
        print("incompleta: " + line)
    for line in errors:
        print("erro: " + line)
    print(
        "ficha labels={} expected={} incomplete={} errors={}".format(
            len(labels), len(expected), len(incomplete), len(errors)
        )
    )
    if errors:
        sys.exit(1)


if __name__ == "__main__":
    main()
