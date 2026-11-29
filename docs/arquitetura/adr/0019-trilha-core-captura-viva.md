# ADR-0019 — Trilha core: captura viva, app residente e cobertura medida

**Status:** Proposto em 27/11/2026 (aprovação do usuário: "bora core", seq 445). Entra no repo como `docs/arquitetura/adr/0019-trilha-core-captura-viva.md` no primeiro commit da branch `feat/core-captura`.

## Contexto

O usuário quer ver o core funcionando e saber onde ele falha. Em 27/11 o estado real, lido no disco e no banco (`%LOCALAPPDATA%\xemnas`), é este:

1. **Nenhuma captura desde 08/11 (falha 6, nova).** São 19 dias e 1.471 transcripts do Claude Code tocados, com zero capturas, zero arquivos na outbox e zero checkpoints novos em `adapter\claude-code\` (o último é de 07/11). O `~/.claude/settings.json` não tem mais nenhum hook do xemnas (`hook prompt|stop|session-end`): ali há só os hooks do Orca e o `verify-on-stop`. O MCP continua no `~/.claude.json`. A última injeção é de 30/10.
2. **Os binários instalados são antigos.** `~/.xemnas/bin/xemnas.exe` é de 26/10 e `xemnas-mcp.exe` de 02/11. A quarentena de pastas não registradas (`f83764e`, 08/11) e as correções de `71233dc` não estão instaladas. Por isso as 646 capturas foram *rejeitadas* (com o envelope apagado) em vez de *quarentenadas* (intactas).
3. **O app só vive quando a janela está aberta.** O drain da outbox, os jobs de extração, a API local (injeção e MCP) e o juiz rodam dentro do processo da janela (`apps/desktop-gpui/src/main.rs`). O drain roda só na partida. Com o app fechado, o `hook prompt` sai em silêncio e nenhum contexto chega.
4. **A métrica não viu a queda.** O `dogfood-report.py` conta o que chegou ao banco, não o que deveria ter chegado. 19 dias sem nenhuma captura viraram "dias sem atividade" e sumiram da tabela.
5. **As 646 rejeitadas.** Os diagnósticos guardam só o código do erro. 341 envelopes sobrevivem em `outbox-backup-2026-11-08\pending`. A retenção de `rejected/` é de 30 dias, então os de 28/10 venceriam no próximo drain. Cópia de segurança feita em `%LOCALAPPDATA%\xemnas\snapshot-2026-11-27\` (`rejected/` + `claude-settings.json`).

## Opções

**A. Ligações dos hooks e instalação**
- A1: corrigir à mão no `settings.json`.
- A2: comando idempotente `xemnas-mcp install-hooks`, com cópia de segurança e verificação, que pode ser repetido a cada build.
  - Escolhida: A2. A1 já se perdeu uma vez sem ninguém ver. A2 vira a base do ticket 22.

**B. Recuperar o que se perdeu**
- B1: reenviar só os 341 envelopes do backup.
- B2: `hook backfill` relendo os transcripts pelo mesmo caminho do `Stop` (ticket 32), filtrado pelos nomes em `rejected/`.
- B3: B2 também para as sessões de 08/11 a hoje, que não estão em `rejected/`.
  - Escolhida: B2 implementada com dois filtros (`--rejected-dir` ou `--since`). B3 só roda com o ok do usuário, por causa do custo de IA. O backfill passa pelo `root.rs` atual: as sessões de agentes caem no repo certo, e o que não for registrado vai para a quarentena, sem custo de IA.

**C. App sempre vivo**
- C1: iniciar a janela com o Windows. Simples, mas fechar a janela mata o core de novo.
- C2: importar a outbox sem janela, com um `--drain-once` agendado. Resolve a captura, mas não a injeção nem o MCP, que exigem a API viva. Hoje é o maior buraco: zero injeções desde 30/10.
- C3: modo residente `xemnas.exe --background` iniciado no logon (`HKCU\...\Run`), sem janela, com instância única. Abrir o app pede ao residente que mostre a janela. Fechar a janela de um residente só a esconde.
- C4: daemon separado sem GPUI. É o mais leve, mas divide o processo dono do SQLite e dos jobs. É grande demais para agora.
  - Escolhida: C3. É o único que mantém captura, injeção e MCP vivos sem mudar quem é dono do banco. O primeiro passo é um spike que mede a RAM e a CPU do GPUI ocioso sem janela. Se passar do orçamento, cai para C2, que perde injeção e MCP com o app fechado, e o usuário decide.

**D. Medir cobertura, e não só volume**
- Métrica de cobertura: sessões do Claude Code no dia contra sessões que o hook viu.
- Contador de desfecho por hook, gravado em arquivo local, só com códigos.
- Desfecho de cada pedido de contexto no banco, com os omitidos por motivo.
- O relatório passa a mostrar dias com sessões e zero capturas como alarme.

## Decisão

1. Os hooks são instalados e verificados por comando (`install-hooks`), nunca à mão. O relatório diário alarma quando a cobertura cai.
2. O instalador copia os binários com bytes extras no fim, para mudar o hash e passar pelo Smart App Control. Isso é provisório até haver assinatura (questão aberta). O binário anterior fica como `.old5`, `.old6`…
3. `project_not_registered` nunca mais apaga o envelope: ele fica na quarentena (já no código desde `f83764e`). Os outros códigos de rejeição gravam no diagnóstico o `canonical_path` e o `project_candidate`, quando conhecidos. São dados locais, da mesma máquina e do mesmo dono do banco. O relatório continua lendo só códigos.
4. O backfill do ticket 32 é `--dry-run` por padrão e idempotente pelo `sha256(idempotency_key)`, além do dedup do ingest.
5. O core roda residente em `--background`, com instância única e drain periódico (10 min), além do drain da partida.
6. "Pronto" da trilha, medido em 7 dias corridos de uso real depois da instalação:
   - pelo menos 95% das capturas de projetos registrados aceitas;
   - zero perdas: nenhuma rejeição fora de `project_not_registered` sem envelope guardado, nenhum `Failed` no hook e nenhum 4xx travado;
   - cobertura de sessões de pelo menos 95%;
   - injeção presente em pelo menos 80% das sessões de projetos registrados com o app vivo.
7. A injeção certa (tickets 24 e 33) fica fora desta trilha. Entra depois, com a auditoria do PM (`auditoria-30.md`) e com os dados desta instrumentação.

## Consequências

- **Positivas:**
  - captura, injeção e MCP passam a funcionar sem depender da janela;
  - uma queda como a de 08/11 aparece no relatório no mesmo dia;
  - a base para a decisão do MVP (ticket 20) passa a ser medida, e não suposta.
- **Custos:**
  - um processo residente (orçamento: ≤ 120 MB de RSS ocioso e ~0% de CPU, medido no spike);
  - jobs de IA rodam mesmo sem o usuário olhar, e o backfill de 19 dias pode custar caro, por isso só roda com o ok;
  - uma chave em `HKCU\Run`;
  - mais um arquivo de contadores em `adapter\claude-code\`.
- **Riscos:**
  - duas instâncias escrevendo no mesmo banco, mitigado pelo lock de instância única;
  - o GPUI sem janela pode não ficar ocioso (o spike decide);
  - o `install-hooks` mexe no `settings.json` global do usuário, mitigado por cópia de segurança, merge que não apaga hooks alheios e verificação.
- **Dívida aceita:**
  - o contorno do hash no lugar de assinatura;
  - o liga/desliga do autostart sai por linha de comando, não pela UI (visual congelado).
