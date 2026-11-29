# ADR-0020: Evals da extração (E1) e do juiz automático (E2)

**Status:** proposto em 28/11/2026. O usuário aprovou o plano e a rodada ao vivo do Haiku na seq 1685.

**Onde entra no repo:** o Executor copia este ADR para `docs/arquitetura/adr/0020-evals-extracao-e-juiz.md`. O número 0019 é do ADR do PR #9, que ainda não foi mergeado. O 0020 fica reservado para este ADR mesmo que o #9 entre depois.

## Contexto

- Os cerca de 25 portões de `tools/core-quality.py` medem a seleção, a injeção, os vínculos, a relevância e o encanamento da triagem e do juiz. Fazem isso sobre fixtures e respostas gravadas. Nenhum portão mede se o que o LLM extrai de capturas reais está certo, é útil ou repete outra coisa.
- A auditoria do PM (`auditoria-30.md`, preliminar) achou:

  | Medida | Resultado |
  |---|---|
  | Corretas | 87% |
  | Úteis | 43% |
  | Duplicadas | 13 de 30 |
  | Claims que repetem a decisão-mãe, no banco | 54% |
  | Proposta ou texto superado gravado como vigente | 4 de 30 |

  A confiança do extrator não separa o bom do ruim: 178 das 208 aceitas e os 12 descartes têm confiança de pelo menos 0,9.
- **O juiz decide quase tudo sozinho.** 196 das 208 decisões confirmadas foram aceitas por ele.
- O juiz não tem nenhuma rodada ao vivo registrada. A triagem tem: Sonnet em 26/10, com 21 de 21 reconhecidas e 28 de 29 barradas. O próprio doc diz "outro modelo exige nova rodada", e a troca para o Haiku em 28/11 aconteceu sem ela.
- **Sinal passivo no banco (28/11, só leitura).** O juiz com Haiku aceitou 38 candidatas e mandou 79 para a pessoa. O juiz com Sonnet tinha aceitado 196, descartado 12 e mandado 36 para a pessoa. A triagem com Haiku deixou passar 37 de 356 turnos, e a com Sonnet 5 de 59. O comportamento mudou, e não se sabe se para melhor.

## Opções

**A. Onde fica o conjunto ouro.**
- A1: no repo, como as fixtures de `tests/fixtures/extraction`.
- A2: local, em `%LOCALAPPDATA%\xemnas\evals\`. O repo guarda só o código, os formatos e os números agregados.
- **Escolhida: A2.** São de 60 a 100 capturas reais de 16 projetos, com conversa e diffs inteiros. A regra do canal proíbe nome de pasta em arquivo versionado (achado 7 do QA), e o conteúdo é ainda mais sensível. As 24 fixtures mascaradas do repo continuam como estão.

**B. Como o rótulo sobrevive a outro modelo ou prompt.**
- B1: rotular de novo a cada rodada.
- B2: o rótulo fica preso ao item, e um item novo herda o rótulo de um item igual da mesma captura (texto normalizado com sobreposição de pelo menos 0,85, o `DUPLICATE_AT` atual). O que não casa vai para uma ficha delta, que só mostra o novo.
- B3: um juiz LLM rotula sozinho.
- **Escolhida: B2.** B1 custa horas por rodada. B3 só depois que um juiz for calibrado contra os rótulos do usuário, que é justamente o que o E2 mede. Para medir o recall, a referência é a lista do que devia ter saído de cada captura (`expected`). Ela não depende de modelo.

**C. Portão.**
- C1: rodar ao vivo no CI.
- C2: as respostas do modelo ficam gravadas por modelo e por versão do prompt. O portão é offline e lê essas respostas.
- **Escolhida: C2**, que é o padrão do repo. A versão do prompt é o sha256 (8 hex) dos prompts que a rodada usou. Se existe conjunto ouro e não existe rodada gravada para a versão atual dos prompts e o modelo do perfil, o portão **falha** com a mensagem `stale: needs live round`. É isso que torna a regra "outro modelo exige nova rodada" executável. Sem conjunto ouro, como no CI, o portão aparece como `SKIP`.

**D. Framework (promptfoo, inspect_ai).** Fica para depois. O formato do repo resolve E1 e E2. A pergunta volta quando quisermos varrer vários modelos e prompts de uma vez.

## Decisão

1. **Conjunto ouro (E1).**
   - 80 capturas sorteadas com semente fixa e estratificadas por projeto e por caminho.
   - Entram as capturas de origem dos 30 itens da auditoria.
   - 20 delas medem recall: o usuário escreve o que faltou extrair.
   - Os rótulos vão por item, e o veredito esperado do juiz sai deles por regra fixa.
2. **Métricas.** Toda taxa vem com o intervalo de Wilson de 95%. Com cerca de 150 itens, a margem fica em torno de ±8 pontos.
3. **Metas e pisos dos portões.** A coluna "Hoje" é a estimativa da auditoria; "—" quer dizer que ainda não foi medido.

   | Medida | Hoje | Meta | Portão |
   |---|---|---|---|
   | **Extrator, saída crua** | | | |
   | Precisão (correta = S) | ~87% | ≥ 0,85 | sim |
   | Duplicadas | ~43% | ≤ 0,15 | sim |
   | Recall estimado | — | ≥ 0,70 | sim |
   | Estado errado (proposta, superada ou justificativa gravada como vigente) | ~13% | ≤ 0,05 | sim |
   | Utilidade | ~43% | ≥ 0,60 | não, só reportada |
   | **Pipeline, só o que foi aceito** | | | |
   | Correta e útil (critério do MVP) | ~40% | ≥ 0,90 | sim |
   | Duplicadas | — | ≤ 0,05 | sim |
   | **Juiz (E2)** | | | |
   | Precisão do aceite (aceitos que o usuário aceitaria) | — | ≥ 0,90 | sim |
   | Barragem (itens que o usuário não aceitaria e o juiz não aceitou) | — | ≥ 0,90 | sim |
   | Itens mandados à pessoa | 68% no Haiku | ≤ 0,30 | sim |
   | Kappa | — | meta 0,8 | não: com ~150 itens o intervalo é largo demais |

   O piso de itens mandados à pessoa existe porque um juiz que manda quase tudo para a pessoa não serve.
4. **Os pisos começam como os números medidos** na primeira rodada rotulada, e sobem até as metas. O portão nunca deixa piorar. Cada rodada nova anota os números no `qualidade-do-nucleo.md`, como os outros portões.
5. **A troca de modelo ou de prompt passa a exigir rodada gravada.** Sem ela o portão falha.
6. **O que pode ir para o repo.** Só os números agregados, com os projetos anonimizados como P01, P02 etc. Nenhuma fala, trecho ou nome de pasta vai para arquivo versionado.

## Consequências

- **Positivas:**
  - a qualidade da memória passa a ter número;
  - a troca de modelo deixa de ser às cegas;
  - a vitória rápida do mem0 e a proibição de repetir a decisão-mãe passam a ter um placar;
  - o critério do MVP fica medido, em vez de suposto.
- **Custos:**
  - de 2 a 3 horas do usuário na primeira ficha, e de 15 a 30 minutos por ficha delta;
  - cada rodada ao vivo do E1 tem de 150 a 250 mil tokens de entrada por modelo;
  - o portão só roda na máquina do usuário.
- **Riscos:**
  - a herança por sobreposição de palavras pode passar o rótulo para um item parecido mas diferente. Para mitigar, só herda dentro da mesma captura, e a ficha delta mostra 10 heranças sorteadas para conferência;
  - a amostra é pequena e o usuário é um só. Para mitigar, os intervalos ficam explícitos e os pisos não ficam acima do que foi medido;
  - o juiz vê as "decisões em vigor" do momento da exportação, não as do momento original. Isso é uma limitação declarada.
- **Fora daqui:** o E3 (a decisão chegou ao agente e foi usada) depende da instrumentação do PR #9 (`0053_context_requests`, `agent_queries.injected_before`, contadores dos hooks) e dos tickets 24 e 33. Vai em outro ADR, depois do merge do #9.
