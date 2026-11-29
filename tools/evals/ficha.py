"""Gera a ficha de rotulagem do E1 a partir de `runs/prod/items.jsonl`.

Cada bloco é uma captura; as capturas da auditoria vão por último, para o
usuário começar antes de terminar a auditoria-30. Os ids ficam num comentário
invisível (`<!-- ids: ... -->`) e o parser os usa na ordem das linhas.

    python tools/evals/ficha.py [--dir PATH] [--out PATH] [--audit PATH]
"""
import argparse
import json
import os

HEADER = """# Ficha E1: extração

Preencha uma linha por item. Campos:

| Campo | Valores | O que significa |
|---|---|---|
| `correta?` | S / P / N | Fiel à origem. P = parcial. |
| `útil?` | S / N | Um agente de código ganharia algo com isso e não leria o mesmo em AGENTS.md, CLAUDE.md ou num doc que ele já carrega. |
| `duplicada?` | não / mãe / outra:<ref> | `mãe` = a claim só repete a decisão-mãe. `outra:<ref>` = repete outro item da ficha ou do contexto. `<ref>` é o número do bloco ou o título curto. |
| `estado` | vigente / proposta / superada / justificativa | `proposta` = o agente sugeriu e você não aprovou. `superada` = a origem foi substituída. `justificativa` = é motivo, não norma. |
| `juiz?` | (vazio) / aceitar / descartar / pessoa | Só quando você discorda da regra derivada. |
| `obs` | livre | |

Nos blocos com `o que faltou:`, escreva uma decisão por linha no formato
`pergunta → escolha`, ou `nada`. Essas linhas formam o conjunto de recall.
"""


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


def audit_numbers(path):
    numbers = {}
    current = None
    with open(path, encoding="utf-8", errors="replace") as handle:
        for line in handle:
            text = line.strip()
            if text.startswith("### ") and "·" in text:
                head = text[4:].split(".", 1)[0].strip()
                current = int(head) if head.isdigit() else None
            elif text.startswith("`id ") and text.endswith("`") and current:
                numbers[text[4:-1]] = current
                current = None
    return numbers


def clean(text, limit=600):
    text = " ".join(str(text or "").split())
    return text if len(text) <= limit else text[: limit - 1] + "…"


def cell(text):
    return clean(text, 300).replace("|", "¦")


def block(capture, items, when, kind, audit):
    lines = ["### {} · {} · {} · {}".format(capture["id"], capture["project"], when, kind)]
    ids = [item["item_id"] for item in items]
    lines.append("<!-- ids: {}; capture: {} -->".format(",".join(ids), capture["capture_id"]))
    origin = capture.get("origin") or ""
    if origin:
        lines.append("")
        lines.append("> " + clean(origin))
    lines.append("")
    lines.append("| item | juiz | correta? | útil? | duplicada? | estado | juiz? | obs |")
    lines.append("|---|---|---|---|---|---|---|---|")
    for item in items:
        label = item["text"]
        if item.get("parent"):
            label = "{} — mãe: {}".format(label, item["parent"])
        mark = ""
        number = audit.get(item["item_id"])
        if number:
            mark = " (auditoria-30 #{})".format(number)
        lines.append(
            "| {}{} | {} |  |  |  |  |  |  |".format(
                cell(label), mark, item.get("verdict") or "—"
            )
        )
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dir", default=default_dir())
    parser.add_argument("--out", default=None)
    parser.add_argument("--audit", default=None)
    args = parser.parse_args()
    args.out = args.out or default_ficha(args.dir)
    args.audit = args.audit or default_audit(args.dir)

    manifest_path = os.path.join(args.dir, "manifest.json")
    items_path = os.path.join(args.dir, "runs", "prod", "items.jsonl")
    with open(manifest_path, encoding="utf-8") as handle:
        manifest = json.load(handle)
    items = []
    with open(items_path, encoding="utf-8") as handle:
        for line in handle:
            line = line.strip()
            if line:
                items.append(json.loads(line))
    audit = audit_numbers(args.audit) if os.path.exists(args.audit) else {}

    by_capture = {}
    for item in items:
        by_capture.setdefault(item["capture_id"], []).append(item)
    order = list(manifest.get("output", [])) + list(manifest.get("no_output", []))
    order += [capture for capture in manifest.get("audit", []) if capture not in order]
    order = list(dict.fromkeys(order))

    recall = set(manifest.get("no_output", []))
    # Dez capturas com saída entram no recall, espaçadas na lista.
    output = list(manifest.get("output", []))
    recall.update(output[:: max(1, len(output) // 10)][:10])
    manifest["recall"] = sorted(recall)

    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        handle.write(HEADER + "\n")
        for number, capture_id in enumerate(order, start=1):
            path = os.path.join(args.dir, "captures", capture_id + ".json")
            with open(path, encoding="utf-8") as source:
                detail = json.load(source)
            origin = ""
            if detail.get("artifacts"):
                origin = detail["artifacts"][0].get("content", "")
            when = (detail.get("received_at") or "")[:10]
            kind = "estrutura" if capture_id in output else "triagem"
            items_here = by_capture.get(capture_id, [])
            lines = block(
                {
                    "id": "C{:02d}".format(number),
                    "capture_id": capture_id,
                    "project": detail.get("project", "P??"),
                    "origin": origin,
                },
                items_here,
                when,
                kind,
                audit,
            )
            handle.write("\n".join(lines) + "\n")
            if capture_id in recall:
                handle.write("\no que faltou:\n\n- nada\n")
            handle.write("\n")

    # O manifesto passa a lembrar o recall usado.
    with open(manifest_path, "w", encoding="utf-8") as handle:
        json.dump(manifest, handle, ensure_ascii=False, indent=1)
    print("ficha {} capturas={} itens={} recall={}".format(args.out, len(order), len(items), len(recall)))


if __name__ == "__main__":
    main()
