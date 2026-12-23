# DECISIONS

Decisões de engenharia e o porquê. Mais recentes no topo.

## D001 — Linguagem: Rust para recompilador e runtime
Rust para o recompilador e o runtime (dispatcher, memória, camadas Win32 e Vulkan).
C apenas para glue inevitável (DXVK Native na fase 1, libadrenotools). Alinhado ao prompt.

## D002 — Estratégia de lifting: x86-64 -> C, compilado por clang para arm64
Escolhido emitir C (não LLVM IR direto) porque: (a) o clang otimiza o C para arm64 com
NEON e barreiras corretas; (b) é o mesmo caminho de projetos x86 reais (recomp-kit,
x64-mac-recomp, Skyrim_Android); (c) depuração é direta. LLVM/inkwell fica como opção futura.

## D003 — Descoberta de funções por `.pdata`
O binário traz tabela de exceção x64 com 51.869 entradas — enumera todas as funções
sem heurística. Usada como raiz de funções, somada a entry point e TLS callbacks.

## D004 — Casamento de ponteiros guest: mapear no image base original
Em vez de traduzir todos os ponteiros, mapeamos a imagem guest no endereço `0x140000000`
(mm novo no runtime; mmap MAP_FIXED em Android/Linux). Assim ponteiro guest == ponteiro
host e não há marshalling. Mesma abordagem do x64-mac-recomp (VA unificado acima do carveout).

## D005 — Insucesso explícito, nunca silencioso
Instruções não liftadas viram `gow_unimpl(rva, mnemonic)` e contam/registram. Coisas como
"fim do jogo" jamais podem ser fingidas. O relatório de cobertura é parte do output do build.

## D006 — Fluxo de build: GitHub Actions só compila; teste é local via ADB
Conforme o prompt: o workflow gera o APK como artifact; o download e o teste
(install/logcat/screencap/medição) acontecem no Termux com o ADB ligado ao aparelho.
O repositório não guarda arquivos do jogo (nem código gerado a partir deles).

## D007 — Reprodutibilidade: código gerado nunca entra no repo
`generated/` é ignorado. O repositório contém só ferramentas e runtime; o usuário
fornece sua cópia do jogo e gera o código localmente.

## D008 — Modelo de fluxo de controle: chamadas C diretas, não trampolim
Recompiladores que roteiam `call`/`ret` por um trampolim central de endereços
quebram porque endereços de retorno caem no meio de funções (não são entradas
válidas). Decisão: chamadas inter-função viram chamadas C diretas (`f_<rva>(cpu)`);
ramos intra-função viram `goto L_<rva>`; apenas alvos computados/desconhecidos vão
para `gow_trampoline`. Provado ponta-a-ponta com um programa sintético (rax=15).

## D009 — x86-64 -> C (não LLVM IR direto)
Mantido de D002. O clang (inclusive o do Termux, que mira
`aarch64-unknown-linux-android24`) otimiza o C para arm64 com NEON e barreiras.
O `.so` do jogo gerado aqui já é arm64 Android real.

## D010 — Sharding do código gerado
O C do jogo tem ~295 MB. Compilar num só TU estoura a RAM (aparelhos com ~1.5 GB
livres) e o próprio CI. Decisão: 1.500 funções por shard (~35 shards de ~3.6 MB),
cada um compilável isolado; protótipos compartilhados em `gow_protos.h`.

## D011 — DXVK Native na fase 1, backend Rust nativo na fase 2
Conforme o prompt: colocar o jogo de pé com DXVK Native (d3d11+dxgi -> Vulkan),
depois substituir por um backend Vulkan nativo em Rust (ash) com DXBC->SPIR-V.
O backend nativo é o alvo final; DXVK é fallback até a paridade.

## D012 — Falha explícita em cada camada
Imports desconhecidos, alvos de salto não resolvidos e instruções não liftadas são
contados e logados (logcat), nunca silenciados. Nenhuma métrica é fabricada;
`docs/PERFORMANCE.md` só recebe números medidos no dispositivo.

## D020 — Chunks .pdata contíguos com fall-through são UMA função
O MSVC emite UMA função lógica como VÁRIOS registros `.pdata` contíguos que caem
um no outro (ex.: o helper de `std::string` `0xb3810` termina no meio da lógica em
`0xb386b`, que continua até `0xb38d9`). O lifter tratava cada registro como uma
função completa e fechava a função C sem transferir para o próximo chunk, então o
chunk retornava cedo com os registradores guest clobberados — em particular `rbp`
ficava com `[string+0x18] = 0xf` (a capacidade SSO do `std::string` do MSVC).
O chamador (`f_4024e0`) usa `rbp` como base de frame, então o próximo acesso
`movdqu [rbp-0x38]` calculava `0xffffffffffffffd7` (exatamente o primeiro
`badstore` do log), destruía o frame e fazia `__security_check_cookie` falhar →
`TerminateProcess(0xC0000409)` (STATUS_STACK_BUFFER_OVERRUN) → loop degradado.
Havia 18.569 chunks assim em 51.869 do `.pdata`.

Correção: `func_end()` agora **segue a cadeia de fall-through** (chunk sem padding
final, última instrução real não-terminadora, e o próximo chunk começa exatamente
onde este termina) e o emissor decodifica a cadeia inteira como uma função só,
com os rótulos/gotos cruzando os limites. O fallback de fall-through simples
(`f_<range_end>(cpu); return;`) fica como rede de segurança.

## D021 — Log de fault de memória com dedup por (rva, addr)
Um guest corrompido em loop apertado gerava 277.027 linhas `badload` idênticas
(455 MB de log), enterrando a causa real e enchendo o armazenamento do aparelho.
Cada par (rva, addr) agora loga uma vez só, com teto de 4096 entradas.

## D022 — `call qword [mem]` carrega o PONTEIRO do slot (não o endereço)
O lifter emitia `gow_call_ptr(cpu, mem_expr(...))` para `call qword [rbx+0x10]`,
passando o ENDEREÇO do slot (`rbx+0x10`) como se fosse a função, em vez de ler o
ponteiro guardado nele. Isso quebrou TODA chamada virtual/objeto-relative — as
vtables do engine — e produzia os `[gow.MISSCALL] indirect target_va=0xb400...10`
(na verdade `param+0x10`). Eram **22.498** sites no binário. Agora usa
`operand_read`, que emite `gow_load(cpu, rbx+0x10, 8)` — o valor correto.

## D023 — Template TLS do módulo é copiado para o bloco TLS de cada thread
O loader do Windows copia `[StartAddressOfRawData, EndAddressOfRawData)` do
diretório TLS para o bloco TLS de cada thread no início dela. O runtime alocava
os 128 slots TLS zerados mas nunca copiava o template, então variáveis
`thread_local` do engine liam 0 e o código dereferenciava NULL (log do device:
store em `rcx=0` no rva 0x400cbb, via `gs:[0x58]` -> `[*tlsp]` -> `[[tls]+0x28]`).
`pe_load` agora registra o template e `GowCpu::new` o copia para o slot 0.

## D024 — Chunks: `call [mem]` + stubs CRT + dedup de log
Além de D020/D022/D023: `getenv`/`wcstombs`/`mbstowcs` implementados (apareciam
como "unimplemented" no boot); log de `badload`/`badstore` com dedup por
`(rva, addr)` (um loop corrompido gerava 455 MB de log e enterrava a causa raiz).

## D025 — Diagnóstico do hang: MISSFN + trace no sampler + template TLS do CPU main
O loop de dispatch incrementava `unimpl` quando um rva não tinha entrada liftada,
mas NÃO logava — então "unimpl=2495" não dizia qual função faltava. Agora loga
`[gow.MISSFN]` uma vez por rva. O sampler também imprime o anel de chamadas
(`[gow.sample.trace]`) do CPU principal. E `refresh_tls_template` copia o template
TLS para o bloco do CPU principal, que é criado ANTES do `load_into` (o template
só era aplicado nos threads novos).

## D026 — Descoberta de funções por ponteiros de código em .rdata/.data (vtables)
O descobridor só seguia `call/jmp rel32` direto. Mas o engine guarda ponteiros de
função em tabelas (vtables, tabelas de handlers/jump) nas seções de dados e as
chama indiretamente. Isso deixava 512 funções em `.text` SEM lift, e o loop de
dispatch caía em `[gow.MISSFN] ... no lifted entry` (build #171, thread principal
travado). Windows x64 garante funções alinhadas a 16 bytes; agora toda seção NÃO
executável é varrida por valores de 8 bytes que apontam para um RVA alinhado a 16
dentro de uma seção executável, e esses RVAs viram entradas. Resultado: 96.324
funções (de 90.943), MISSFN caiu de 512 → 1 (o único restante é `0xd4e660`, um
ponteiro em `.rdata` que não é código, e o dispatch o ignora).

## D027 — Shell/disco/console: o boot para de mentir "Sem espaço/permissão"
Com o D026 o jogo passou a chegar MUITO mais longe: boot real até `SHGetKnown
FolderPath`, `GetDiskFreeSpaceExW` e um `MessageBox` de erro. Faltavam:
- `SHGetKnownFolderPath`: cria "SavedGames"/"Documents" sob o game dir e devolve o
  caminho em wide-string alocada (antes: unimplemented → "Permissions Error:
  Unable to access Saved Games" em loop).
- `GetDiskFreeSpaceExW`/`W`: `statvfs` do game dir (antes: unimplemented → 0 →
  "Not Enough Disk Space" em loop).
- `GetDiskFreeSpaceW`, `setvbuf`, `LocalAlloc/Free`, `CoTaskMemAlloc/Free`,
  `GetConsoleWindow`/`ShowWindow`/`DestroyWindow`/`FreeConsole`.

## D028 — DXVK 3.1.1 rejeita o Turnip por `storageBuffer8BitAccess=0` (relaxado, estilo Sarek)
Diagnóstico no aparelho (sonda que usa o MESMO `vkGetInstanceProcAddr` entregue ao
DXVK): o driver é `Turnip Adreno (TM) 660 api=1.3.363`, ou seja É Vulkan 1.3 — mas
`vkGetPhysicalDeviceFeatures2` retorna `storageBuffer8BitAccess=0`. O DXVK 3.1.1
tem essa feature como **obrigatória** (`ENABLE_FEATURE(vk12, storageBuffer8Bit
Access, true)`), então rejeita o adapter ("Skipping: Device does not support
required feature") → `No adapters found` → `CreateDXGIFactory1 -> 0x80004005`.

A comunidade resolve isso com o **DXVK-Sarek** (pythonlover02/DXVK-Sarek), que
marca exatamente essas exigências como opcionais em GPUs mobile. O patch
`tools/patches/0006` faz o mesmo no DXVK 3.1.1:
- `GOW_RELAX(require)` torna todas as features/extensões obrigatórias **opcionais**
  (as que o driver suporta continuam sendo habilitadas; só o portão de boot sai);
- o gate de apiVersion cai para 1.1;
- o gate de 256 bytes de push-constant (Turnip expõe 128) é relaxado.
Assim uma feature ausente vira glitch de render, não falha de inicialização.

## D029 — DXVK-Native continua o backend padrão? Não: backend NATIVO em paralelo
Além do DXVK (patch 0006), o projeto ganha um backend Vulkan **nativo em Rust**
(sem tradução D3D11), selecionável por env var, para não depender do DXVK. Os dois
coexistem; a seleção é por `GOW_GFX_BACKEND` (default `dxvk`).

## D030 — Chamadas COM virtuais despachadas para código host (DXVK)
Com o D029/patch 0006 o DXVK aceitou o Turnip e `CreateDXGIFactory1` retornou
`S_OK`. O passo seguinte falhou: o jogo chama os MÉTODOS VIRTUAIS da factory
(`CreateSwapChain`, `GetAdapter`, ...), cujo código vive DENTRO do
`libdxvk_dxgi.so`. O `gow_call_indirect` tratava esses endereços host como
MISSCALL. Agora:
- `hostcall` mantém um registro de faixas de código host chamável;
- `graphics` registra, no dlopen de cada backend, as faixas executáveis lidas de
  `/proc/self/maps`;
- `gow_call_indirect`, se o alvo cai numa faixa registrada, faz o marshaling dos
  registradores MS-x64 do guest para a chamada host e guarda o retorno em RAX
  (o mesmo caminho já usado para imports da IAT).

## D031 — Pool de VRAM do engine além do bloco: páginas mapeadas sob demanda + bug de registrador
Comparando com o DXVK (que também trava, mas NUNCA falha nesse ponto), achei a causa
do aborto em `f_40a610`: o gerenciador de VRAM do engine monta uma free-list andando
em chunks de 0x10000 e acessa alguns GiB ALÉM do bloco que recebeu; nosso heap
mmap não tinha nada mapeado lá, então o store dava SIGSEGV e abortava o boot.

Correções:
- `gow_load`/`gow_store`: quando a página pertence (ou está a ≤8 GiB de) uma reserva
  nossa, fazem `mmap(MAP_FIXED)` dessa única página e repetem — igual ao Windows, onde
  um reserve de `VirtualAlloc` é VA válido. Nunca mapeia dentro da imagem do jogo.
- Bug real: `kernel32!malloc` compartilhava o handler de `HeapAlloc` e lia o tamanho
  de R8 em vez de RCX, então um `malloc(32 MiB)` devolvia um bloco de tamanho errado.
- `VirtualAlloc` ganha um pequeno slack e alinhamento de 64 KiB (granularidade).

Resultado (host runner, Turnip): o jogo REAL passa do `f_40a610`, roda o `_initterm`
completo e entra no loop de jobs com as 6 threads de trabalho — sem abortar
(exit=timeout, não SIGSEGV). Antes: SIGSEGV antes de qualquer thread.

## D035 — `try_back_page` nunca remapeia página já mapeada (corrupção do TEB)
O boot era não-determinístico: em ~50% dos runs `gs:[0x58]` (TLS array) virava 0
logo depois de uma reserva de heap crescer, e o `operator new` do engine
devolvia `param` base-0 (`0x0`, `0x80`, ...). O `[gow.tebtrace]` mostrou o MESMO
TEB criado, com `[teb+0x58]` passando de válido para 0 na mesma milissegundo da
linha `[gow.heap] reserved=1696MiB`.

Causa: `plausible_mem` chamava `try_back_page` antes de qualquer checagem e o
`try_back_page` considerava "perto" (raio de 8 GiB) de uma `BIG_RANGE` qualquer
página — inclusive o TEB, o stack guest e os blocos TLS, que são alocações
normais do malloc do host em `0xb400_0077...`. O `mmap(MAP_FIXED|ANON)` zerava a
página viva. Correção: `page_already_mapped()` via `mincore()` antes do
`MAP_FIXED`; se a página existe, apenas memoriza em `backed_pages()` e retorna.
Mantém-se a ordem antiga (`try_back_page` antes de `is_mapped`) porque o cache de
`/proc/self/maps` pode estar defasado; o guard de `mincore` é o que torna a
chamada segura.

## D036 — DXVK no host com WSI SDL2 (X11) e ponte HWND→`SDL_Window*`
O DXVK do APK usa `vkCreateAndroidSurfaceKHR`/`ANativeWindow` e não apresenta no
X11 do harness. O DXVK Native 3.1.1 tem WSI SDL2; `tools/build_dxvk_host.sh`
compila `libdxvk_dxgi.so`/`libdxvk_d3d11.so` com `-Dnative_sdl2=enabled` (e o
patch 0006 de relaxamento para Adreno/Turnip). O WSI trata o `OutputWindow` do
D3D11 como um `SDL_Window*` literal (`reinterpret_cast`), então
`runtime/src/sdl2win.rs` cria uma janela SDL2 real (dlopen, sem link) e o
handler de `user32!CreateWindowExA` devolve esse ponteiro como HWND.
`GOW_DXVK_WSI=SDL2` seleciona o driver e `GOW_DXVK_DIR` aponta as `.so`.
Handlers mínimos de janela (`GetClientRect`, `ShowWindow`, `PeekMessageA`,
`MonitorFromWindow`, `EnumDisplaySettingsA`, ...) foram adicionados para o
engine/DXGI não receberem 0.

## D037 — Descoberta de funções "address-taken" (`lea` RIP-relativo) + `func_map` cacheado
O boot travava no gerenciador de jobs (`0xcf98c0`, dequeue) sem chegar a criar a
janela. O `[gow.sample]` mostrava o main thread preso em `rva=0x156250` com
`unimpl` crescendo, e o gdb mostrou que `0x156250` é uma função real (um
comparador `std::less`, com **369 referências `lea rax,[rip+disp]`**) que **não
tinha entrada liftada**: o lifter só semeava (a) alvos diretos de `call`/`jmp` e
(b) ponteiros **absolutos** em seções de dados. Uma função cujo endereço é
materializado por `lea` (RIp-relativo) não tem `.pdata` nem ponteiro absoluto,
então ficava de fora; a chamada indireta virava `MISSFN`, que apenas **retorna
sem executar** — o loop de registro/comparação do engine então repetia para
sempre.

Correções:
- `recompiler/src/lift.rs`: na descoberta por fixpoint, seguir também
  `lea reg,[rip+disp]` cujo alvo cai em `.text`, 16-alinhado, e semear como
  entrada (mesma heurística do scan de ponteiros). Isso adicionou ~1180 funções
  (96324 -> 97506), incluindo `f_156250` e `f_d37ba0`.
- `runtime/src/dispatch.rs::gow_run`: só montar o `func_map` (HashMap de 97k
  entradas) quando ele está vazio. `crt::call`/`call_guest` reentram em `gow_run`
  para cada callback de `_initterm`/qsort e o rebuild do mapa dominava o perfil.

## D038 — `_beginthreadex`/`CreateThread` honram `CREATE_SUSPENDED` (initflag & 4)
O engine cria os workers do job system com `CREATE_SUSPENDED` (initflag=4): a
thread nasce parada, o engine preenche o struct do job (o campo `[param+0x10]`,
o corpo do worker) e só então chama `ResumeThread`. Rodávamos a thread
imediatamente, então o worker lia `[param+0x10]=0` e chamava um ponteiro nulo,
morrendo na hora. Agora `ThreadTable` tem um *start gate* por thread: quando
`suspended`, o host thread bloqueia na condvar até `ResumeThread(handle)` abrir o
gate; `SuspendThread` fecha de novo. `_beginthreadex` lê o `initflag` (5º
argumento, `[rsp+0x28]`) e `CreateThread` lê o `flags` (5º argumento) e repassa.

## D039 — `TlsSetValue`/`FlsSetValue` usam o MESMO array que `gs:[0x58]`
O engine lê o "fiber atual" com `mov rax,[gs:0x58]; mov rcx,[rax]; ... [rcx]`,
acessando o **ThreadLocalStoragePointer** (o array de *expansion slots*). O
runtime antigo guardava `TlsSetValue`/`FlsSetValue` dos índices <64 num bloco
inline separado (TEB+0x148), então um valor gravado via FLS era invisível para
as leituras TLS cruas compiladas no binário — o job system gravava seu fiber e
lia 0 de volta, chamando `SwitchToFiber(0)`. Agora ambos usam
`[gs:0x58][idx]`.

## D040 — Fibers fiéis a corrotina (handoff por thread host)
`SwitchToFiber` é um switch de corrotina **real**: um worker dá o switch no
*meio* da execução e espera ser retomado exatamente ali, com registradores e
pilha intactos. A emulação antiga rodava o fiber alvo como chamada aninhada
(só funciona se o fiber roda até o fim); num loop yield/resume isso trava. O
novo `runtime/src/fibers.rs` dá a **cada fiber sua própria thread host e seu
próprio `GowCpu`** (registradores + pilha + TEB) e `SwitchToFiber` faz handoff:
a thread chamadora concede o bastão ao alvo e bloqueia até alguém devolvê-lo.
Assim um switch suspende exatamente uma thread e retoma exatamente uma — a mesma
semântica observável de uma corrotina stackful, sem `swapcontext` (ausente no
bionic do Termux). `CreateFiber`/`ConvertThreadToFiber`/`GetCurrentFiber` usam
handles em `0x0f00_...`, distintos dos thunks de hostcall.

## D041 — `call [reg/mem]` é uma chamada INDIRETA (executa inline, não agenda)
`gow_call_ptr` tratava `call qword [rbx+0x10]` como um `jmp`: apenas gravava o
alvo em `next_rva` e retornava. O chamador então **continuava** executando o
código após o `call` — no worker do job system isso significava executar
`xor ecx,ecx` + `call _endthreadex` e sair **antes** de o job rodar, e o
escalonador via o descritor de job zerado (`SwitchToFiber(0)`). Corrigido: como
o modelo do lifter é de chamadas C aninhadas (D008), `gow_call_ptr` resolve o
alvo e, se estiver no `func_map`, chama `f_target(cpu)` inline e retorna (o `ret`
do alvo é um `return` C). Thunks de hostcall e código host continuam iguais;
alvo em-imagem sem lift cai no despacho adiado.

## D042 — alvos de branch condicional (`jcc`) fora de `.pdata` viram entradas
`je 0x400a0b` salta para um epílogo compartilhado que **não** está em `.pdata`
nem é alvo de `call`/`jmp` direto. O lifter só descobria alvos de `call`/`jmp` e
ponteiros/`lea`; então esse alvo ficava fora do corpo e virava
`trampoline miss -> rva=0x400a0b`, matando o worker (o fibre morria no
`f_400964`). Agora, na descoberta por fixpoint, todo alvo de `jcc` que cai em
`.text` e **fora de qualquer função `.pdata`** é semeado como entrada. (Alvos
dentro de `.pdata` já são inlinados por `goto L_`; semear tudo duplicava todas as
funções — 269.950 vs 120.505.) 97.506 -> 120.505 funções.

## D043 — Estado do job system: fibers funcionam; falta o JobManager inicializar
Após D038–D042 o engine chega ao **job system** com o sistema de fibers
completo e correto:
- 30 `CreateFiber` (24 workers `[param+0x10]=0xd37a50`, 6 `0xd378d0`),
- 6 workers `_beginthreadex` (CREATE_SUSPENDED, D038),
- handoffs reais `SwitchToFiber` entre fibers (D040),
- `_initterm` completo sem `trampoline miss` nas funções de boot.

O bloqueio restante: o **`main`** (`f_4058e0`) chama o pump (`f_9c4cc0`) com
`this = [0x141188b08] = 0`, e o pump gira no dequeue (`f_98c0`) com a fila vazia;
o job manager só inicializa esse global em `f_40f2f8`, que **não é alcançado**
antes do pump. Como o engine cria os workers (que estão em `f_40f2bd → f_40f2f8`)
por outro caminho, o objeto do JobManager acaba criado mas o ponteiro global
continua 0 no primeiro pump. Falta localizar por que o caminho de boot
(`f_40ef50` → `f_40f25e` → `f_40f2bd`) não inicializa o global antes do pump —
o próximo ponto a corrigir.

Nota: D041 mudou `_initterm` de 2653 para 2528 inicializadores alcançados. Com o
`call [reg/mem]` antigo (agendado) a contagem era maior porque o chamador
executava código antes do alvo — despachos espúrios. O comportamento inline é o
correto; ambos chegam ao mesmo bloqueio.

Diagnóstico descartado: `GetModuleFileNameW`/`getenv` no `f_40ef50` funcionam; a
duplicação do corpo do `_beginthreadex` em 4 funções já existia antes de D042.

## D044 — nop de alinhamento no fim do chunk é fall-through (causa raiz do D043)
O chunk `.pdata` `[0x40efc2,0x40f1c0)` termina com `mov [rax+rdi],r14b` +
`nop` de 8 bytes. `chunk_continues` só seguia a cadeia se a última instrução
real terminasse exatamente no fim do chunk, então `f_40ef50` retornava em C
antes de registrar os managers (`[0x141188b08]` ficava 0) e criar a Async
FileIO Worker — o pump do main girava com `this=0`. Correção: `nop` final
conta como atravessável (só `int3` é padding), nos dois lugares do lifter.
Lift: 6.590.529 -> 6.624.572 instruções (+34.043 recuperadas em todo o
binário). Reproduzido e verificado no host x86_64 (llvmpipe, backend
nativo): boot passa do registro e para no próximo bloqueador, loop em
`0x4af160-0x4af187` após o `_initterm`.

## D045 — guard dispatch `jmp *rax` + TLS por thread/fiber + janela real
O stub CFG `__guard_dispatch_icall_fptr` (RVA 0xd3ac00, `ff e0` = `jmp *rax`,
sem entrada .pdata) nunca era liftado: toda chamada indireta roteada por ele
morria como trampoline/MISSCALL — inclusive o walk da tabela do callback TLS
que inicializa thread_local. `gow_call_ptr`/`gow_call_indirect` agora resolvem
stub `jmp reg` não-liftado através do registrador (hops limitados, teste de
decode). Callback TLS guest passa a rodar THREAD_ATTACH/DETACH em cada thread
criada (antes só main). Fiber herda o array TLS da thread que o executa no
SwitchToFiber (semântica Windows; antes cada fiber tinha TLS isolado e o
índice do pool do alocador lia -1). GetModuleFileNameW escrevia só o byte
baixo de cada wchar e dividia nSize por 2 (caminho de config garbled,
fopen("")); CreateWindowEx lia endereço do slot de stack em vez do valor
(size garbage) — janela SDL real 1920x1080 "God of War" criada, com retry sem
SDL_WINDOW_VULKAN quando o Vulkan headless não tem VK_KHR_surface.
SetThreadExecutionState e WSAStartup (WSOCK32 ord115) implementados.
Resultado: boot chega à criação da janela; corrida restante do registro do
pool per-thread ainda faz o shuffle girar em parte das runs.

## D046 — jcc cross-chunk + printf real (config path)
Discovery só semeava alvo de `jcc` fora de qualquer chunk .pdata; um `je`
para o meio do chunk seguinte (worker Async FileIO `je 0x9c508f`) virava
trampoline miss e matava o worker. Agora semeia todo alvo fora do chunk do
branch. `__stdio_common_vsprintf` era stub retornando 0: o jogo monta o
caminho de config com `sprintf("%s%c%s", dir, '\\', "exec\configuration.pcpath")`,
o buffer ficava vazio, `fopen("")` falhava, a leitura do Async FileIO
falhava e o jogo chamava TerminateProcess(0xC0000409) seguindo degradado
(pool com base baixa, shuffle infinito). Implementado motor printf
(%s/%ls/%c/%d/%u/%x/%f/flags/width/precision) sobre a va_list guest, com
testes; fopen("") sumiu e o jogo passou a logar os adapters D3D.
Diagnóstico GOW_POOLTRACE=1 loga criação/alloc dos pools do alocador.

## D047 — libsce TextureSpec/getSizeAlign reais (fim do envenenamento do pool)
O stub genérico `libsce* -> 0` não escrevia o out-param escondido de
`Texture::getSizeAlign` (SizeAlign {u32 size, u32 align} em RDX, this em
RCX): o jogo lia lixo de stack {size=0x28/0x1, align=0}, o alloc top-down
com align=0 inseria descritor de base ~0 na free-list do Root e todo alloc
seguinte retornava offset baixo (factory 0x10, WwiseHeap base 0x4000,
shuffle infinito). Implementado `steam::sce_call`: TextureSpec::init,
Texture::init (regs 0x20), getSizeAlign linear (mips/slices/cubemap/BC,
align 256), initAs*, DataFormat build/getters e os out-params do
GpuAddress. Resultado: sem TerminateProcess, sem INSERT-LOW, boot passa
do factory e entra em carregamento (sample 0x40358b contando, calls_missed=1).

## D048 — movss/movsd escalar com largura real; DEVMODEA 156B
Dois pisões de cookie GS: (1) EnumDisplaySettings escrevia 220B (DEVMODEW)
no buffer DEVMODEA de 156B de f_403440, zerando cookie/xmm; offsets de
campo também errados (corretos A: bits+104 w+108 h+112 freq+120).
(2) movss/movsd gerados como load/store xmm de 16B: em f_44d040 o store
escalar pisava o cookie e o count da config (alloc 0xc0000040 NULL).
Runtime decodifica o opcode em rip (F3=movss 4B, F2=movsd 8B) em
gow_load/store_xmm e gow_xmm_movaps; lifter deve emitir largura explícita
na próxima regeneração.
