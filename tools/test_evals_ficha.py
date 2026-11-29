"""Tests of the E1 labeling sheet parser."""
import os
import sys

sys.path.insert(0, os.path.dirname(__file__))

from evals import parse_ficha  # noqa: E402

FICHA = """# Ficha

<!-- ids: a,b; capture: c1 -->

| item | juiz | correta? | útil? | duplicada? | estado | juiz? | obs |
|---|---|---|---|---|---|---|---|
| Q → A | accepted | S | N | não | vigente |  | ok |
| X → Y |  |  |  |  |  |  |  |

<!-- ids: c; capture: c2 -->

| item | juiz | correta? | útil? | duplicada? | estado | juiz? | obs |
|---|---|---|---|---|---|---|---|
| R → S | human | P | S | outra:C01 | proposta | pessoa |  |

o que faltou:

- P → Q

- nada
"""


def write(tmp_path, text=FICHA):
    path = tmp_path / "ficha.md"
    path.write_text(text, encoding="utf-8")
    return str(path)


def test_parses_one_block(tmp_path):
    labels, expected, incomplete, errors = parse_ficha.parse(write(tmp_path))
    assert errors == []
    assert len(labels) == 2
    assert labels[0]["item_id"] == "a"
    assert labels[0]["correct"] == "yes"
    assert labels[0]["useful"] is False
    assert labels[1]["duplicate"] == "other:C01"
    assert labels[1]["judge_override"] == "needs_human"
    assert incomplete == ["linha 8: em branco"]
    assert expected == [{"capture_id": "c2", "text": "P → Q"}]


def test_invalid_value_is_an_error(tmp_path):
    text = FICHA.replace("| S | N |", "| talvez | N |")
    _, _, _, errors = parse_ficha.parse(write(tmp_path, text))
    assert errors and "valor inválido" in errors[0]


def test_invalid_duplicate_is_an_error(tmp_path):
    text = FICHA.replace("| S | N | não | vigente |", "| S | N | sim | vigente |")
    _, _, _, errors = parse_ficha.parse(write(tmp_path, text))
    assert errors and "valor inválido" in errors[0]


def test_empty_duplicate_is_no(tmp_path):
    text = FICHA.replace("| S | N | não | vigente |", "| S | N |  | vigente |")
    labels, _, _, errors = parse_ficha.parse(write(tmp_path, text))
    assert errors == []
    assert labels[0]["duplicate"] == "no"


def test_incomplete_row_is_listed(tmp_path):
    text = FICHA.replace("| S | N | não | vigente |", "| S |  |  |  |")
    _, _, incomplete, errors = parse_ficha.parse(write(tmp_path, text))
    assert errors == []
    assert any("faltam campos" in line for line in incomplete)
