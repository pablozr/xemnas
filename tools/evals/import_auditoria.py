"""Importa a coluna final da auditoria-30 para os blocos marcados da ficha.

Só depois de o usuário avisar que terminou. Lê a coluna "final (você)" de
`auditoria-30.md` e preenche `correta?`, `útil?`, `duplicada?`, `estado` e
`juiz?` nas linhas marcadas `(auditoria-30 #n)` da ficha. Não anexa blocos e
não toca no arquivo da auditoria.

    python tools/evals/import_auditoria.py [--ficha PATH] [--audit PATH] [--dir PATH]
"""
import argparse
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


def default_audit(directory):
    return os.environ.get("XEMNAS_AUDIT") or os.path.join(directory, "auditoria-30.md")


def final_column(path):
    """By item number: (correct, useful, error, observation) from the final row."""
    rows = {}
    number = None
    with open(path, encoding="utf-8", errors="replace") as handle:
        for raw in handle:
            line = raw.strip()
            if line.startswith("### ") and "·" in line:
                head = line[4:].split(".", 1)[0].strip()
                number = int(head) if head.isdigit() else None
                continue
            if line.startswith("|") and number:
                cells = [cell.strip() for cell in line.strip("|").split("|")]
                if cells and "final" in cells[0].lower():
                    rows[number] = (
                        cells[1] if len(cells) > 1 else "",
                        cells[2] if len(cells) > 2 else "",
                        cells[3] if len(cells) > 3 else "",
                        cells[4] if len(cells) > 4 else "",
                    )
    return rows


def correct(value):
    text = value.strip().lower()
    if text in ("sim", "s", "yes"):
        return "S"
    if text in ("parcial", "p", "partial"):
        return "P"
    if text in ("não", "nao", "n", "no"):
        return "N"
    return ""


def useful(value):
    text = value.strip().lower()
    if text in ("sim", "s", "yes"):
        return "S"
    if text in ("não", "nao", "n", "no"):
        return "N"
    return ""


def duplicate(error, kind):
    text = error.lower()
    if "duplicada" in text:
        return "mãe" if kind == "claim" else "outra"
    return "não"


def state(error, observation):
    text = (error + " " + observation).lower()
    if "superad" in text:
        return "superada"
    if "propost" in text:
        return "proposta"
    if "justificativa" in text or "motivo" in text:
        return "justificativa"
    return "vigente"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ficha", default=None)
    parser.add_argument("--audit", default=None)
    parser.add_argument("--dir", default=default_dir())
    args = parser.parse_args()
    args.ficha = args.ficha or default_ficha(args.dir)
    args.audit = args.audit or default_audit(args.dir)

    finals = final_column(args.audit)
    if not any(correct(cor) and useful(use) for cor, use, _, _ in finals.values()):
        sys.exit("auditoria ainda sem coluna final preenchida")

    # A ficha diz o tipo de cada item; a auditoria só tem o erro.
    kinds = {}
    with open(args.ficha, encoding="utf-8") as handle:
        lines = handle.readlines()

    out = []
    ids = []
    row = 0
    filled = 0
    for line in lines:
        stripped = line.strip()
        comment = COMMENT.search(stripped)
        if comment:
            ids = [item for item in comment.group("ids").split(",") if item]
            row = 0
            out.append(line)
            continue
        if stripped.startswith("### "):
            ids = []
            row = 0
            out.append(line)
            continue
        if stripped.startswith("|") and ids:
            cells = [cell.strip() for cell in stripped.strip("|").split("|")]
            if cells and cells[0].lower() == "item":
                out.append(line)
                continue
            if cells and cells[0] and set(cells[0]) <= set("-: "):
                out.append(line)
                continue
            index = row
            row += 1
            if index < len(ids):
                mark = re.search(r"\(auditoria-30 #(\d+)\)", cells[0])
                if mark:
                    number = int(mark.group(1))
                    if number in finals:
                        cor, use, error, observation = finals[number]
                        if correct(cor) and useful(use):
                            kind = "claim" if "claim" in " ".join(cells).lower() else "candidate"
                            cells = (
                                cells[:2]
                                + [
                                    correct(cor),
                                    useful(use),
                                    duplicate(error, kind),
                                    state(error, observation),
                                    "",
                                ]
                                + cells[7:]
                            )
                            out.append("| " + " | ".join(cells) + " |\n")
                            filled += 1
                            continue
            out.append(line)
            continue
        out.append(line)

    with open(args.ficha, "w", encoding="utf-8") as handle:
        handle.writelines(out)
    print("auditoria importada: linhas preenchidas={}".format(filled))


if __name__ == "__main__":
    main()
