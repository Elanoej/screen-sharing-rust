# screen-sharing-rust

Compartilhamento de tela em tempo real dentro de um app Tauri: a captura roda no Rust, o encode é por hardware e o decode é feito pelo WebCodecs no WebView. Hoje o vídeo não sai do processo; o objetivo é que ele saia cifrado, por um relay que não consegue ler a tela.

## O produto

- Um host transmite para **~5 espectadores simultâneos**, todos em apps Tauri.
- **O relay não consegue ler a tela** — cifra ponta a ponta.
- Quem entra no meio do fluxo vê imagem em **menos de ~2 s**.
- A rede ruim de um espectador **não degrada** a experiência dos outros.
- Entrada por link, com modo **público ou privado**, trocável ao vivo.

Não-objetivos da fase 1: áudio (fase 2), expulsar espectador, espectador em navegador, gravação, contas de usuário e transcodificação no relay.

## A ideia

Quatro decisões guiam o projeto:

1. **Um payload, dois destinos.** O formato que vai para a rede é o mesmo que vai para o preview local: AVCC, com fronteiras de NAL explícitas. Isso elimina a classe de bug em que o preview funciona e o remoto não.
2. **O relay é burro por design.** Ele repassa datagramas, cacheia config e o último IDR por camada, e escolhe a camada de cada espectador. Nunca decifra mídia nem controle, e nunca decide quem entra.
3. **Hardware primeiro, CPU como rede de segurança.** No Windows tenta `h264_nvenc` (NVIDIA) → `h264_amf` (AMD) → `h264_qsv` → `h264_mf` (Media Foundation HW). No Linux tenta `h264_nvenc` (NVIDIA) → `h264_vaapi` (AMD Mesa / Intel via `/dev/dri/renderD*`) → `h264_amf`. Só cai para `openh264` (CPU) se nenhum encoder de GPU abrir. Todos os caminhos de GPU consomem **NV12** direto, CBR, baixa latência, PTS real em microssegundos e GOP de 2 s.
4. **Medir, não adivinhar.** Cada segundo o backend imprime quanto custou cada estágio e *quem* está limitando a taxa — e envia um resumo JSON (`kind = 3`) para o HUD do preview local. Sem isso, "está lento" é opinião; com isso, é um número.

## Pipeline local

```
┌─ captura nativa (capture/) + FramePool (reuso 8,3 MB) ─┐
│  Windows: DXGI Desktop Duplication (multi-adaptador)   │
│  Linux Wayland: PipeWire via xdg-desktop-portal        │
│  Linux X11: MIT-SHM (XShmGetImage) / fallback GetImage │
│  frame BGRA/RGBA nativo, sem byte-swap escalar         │
└────────────────────────┬───────────────────────────────┘
                         │ sync_channel(2) + FramePool
                         ▼
         take_latest() + FramePacer (limita >target_fps)
                         ▼
┌─ conversions ──────────────────────────────────────────┐
│  resize (fast_image_resize, rayon) → até 1920×1080     │
│  pula resize quando fonte ≤ alvo                       │
│  BGRA/RGBA → NV12 (GPU) ou I420 (CPU), BT.709 limited  │
└────────────────────────┬───────────────────────────────┘
                         ▼
┌─ encoder (ffmpeg-next / openh264) ─────────────────────┐
│  Win: h264_nvenc · h264_amf · h264_qsv · h264_mf       │
│  Linux: h264_nvenc · h264_vaapi (DRM/HWFrame) · amf    │
│  CBR · baixa latência · PTS real (1 µs) · GOP 2 s      │
└────────────────────────┬───────────────────────────────┘
                         ▼
┌─ bitstream + packager ─────────────────────────────────┐
│  Annex-B → Access Units → AVCC (filtra AUD/Filler)     │
│  avcC emitido só quando muda (suporta High Profile)    │
└────────────────────────┬───────────────────────────────┘
                         ▼
        Tauri Channel  [kind][payload]
                         ▼
┌─ frontend ─────────────────────────────────────────────┐
│  VideoDecoder (WebCodecs, prefer-hardware c/ fallback) │
│  requestAnimationFrame → canvas · request_keyframe()   │
└────────────────────────────────────────────────────────┘

        ┄┄┄ (fase 2) mesmo payload AVCC → relay → QUIC ┄┄┄
```

Quando a fonte já cabe no alvo (ex.: monitor 1920×1080 no preset `1080p60`), o resize é pulado (`conversions.rs`) e o frame BGRA vai direto para a conversão SIMD `BGRA → NV12` (~1,7–2,1 ms em 1080p).

## Contrato de fio

Toda mensagem do Rust para o WebView começa com um byte que diz o que vem depois. É o mesmo contrato lido em `src/components/ScreenShareView.tsx` — e os tipos `0`/`1`/`2` reaparecem no header da rede.

| byte 0 | payload | quando |
|---|---|---|
| `0` | Access Unit em AVCC de um frame delta | a cada frame |
| `1` | Access Unit em AVCC de um keyframe | a cada IDR |
| `2` | `avcC` (AVCDecoderConfigurationRecord) | antes do primeiro keyframe, e quando muda |
| `3` | JSON de telemetria local (`fps`, `bitrate_kbps`, `encoder`, `capture`, …) | a cada 1 s |

Tanto o WebKitGTK (Linux/GStreamer) quanto o WebView2 (Windows/Chromium) aceitam H.264 em AVCC com `avcC` em `description`. O frontend deriva a string do codec (`avc1.PPCCLL`) dos bytes 1..3 do `avcC`.

## Breakpoints de qualidade

Um **breakpoint** não é uma opção de menu: é um orçamento validado. Para um par (resolução, fps) valer como breakpoint, três coisas precisam concordar:

1. **A captura entrega essa taxa.** No Wayland/GNOME e no DXGI (Windows), a captura é *damage-driven*: só emite frame quando a tela muda. No X11 (MIT-SHM) o loop mantém ritmo constante no fps alvo. Em monitores 144/240 Hz o `FramePacer` e o DXGI evitam desperdiçar readback/encode acima do alvo.
2. **O encoder declara essa taxa e usa PTS real.** `time_base = 1/1_000_000` com `frame_rate = fps/1` e GOP de `2 × fps`, mantendo bitrate CBR e timing coerentes.
3. **O custo por frame cabe no orçamento com folga.** Em 1080p60 o orçamento é 16,7 ms; sem resize, `BGRA → NV12` (~1,7–2,1 ms) + encode em GPU (~0,5–1,5 ms) + parse/pack/IPC (<0,2 ms) totaliza ~2,5–4 ms (<25% do orçamento).

| Breakpoint | Alvo máximo | Pixels | Bitrate CBR | Orçamento/frame | Status |
|---|---|---|---|---|---|
| **720p30** | 1280×720 @ 30 | 0,92 M | 2,5 Mbps | 33,3 ms | ✅ integrado |
| **720p60** | 1280×720 @ 60 | 0,92 M | 5,0 Mbps | 16,7 ms | ✅ integrado |
| **1080p30** | 1920×1080 @ 30 | 2,07 M | 5,6 Mbps | 33,3 ms | ✅ integrado |
| **1080p60** | 1920×1080 @ 60 | 2,07 M | 9,0 Mbps | 16,7 ms | ✅ integrado (padrão) |

Monitores maiores (1440p, 4K ou ultrawide 3440×1440) são reduzidos preservando a proporção dentro da caixa `1920×1080` (ex.: `3440×1440 → 1920×804`), mantendo o orçamento de pixels ≤ 1080p.

## Camada de rede

O design está fechado em [`docs/superpowers/specs/2026-11-22-camada-de-rede-design.md`](docs/superpowers/specs/2026-11-22-camada-de-rede-design.md). O resumo:

**Relay próprio e burro.** Host e espectadores abrem conexão **de saída** para o relay; ninguém abre porta, não há ICE/STUN. O relay autentica o host (a identidade de quem transmite não é segredo) e trata espectadores como anônimos.

**QUIC.** Uma conexão por participante: **datagramas** para mídia — frame perdido é frame pulado, sem retransmissão e sem head-of-line bloqueando os demais — e **um stream confiável** para controle (entrada, aprovação, troca de camada, pedido de keyframe). TLS 1.3 embutido.

**AVCC no fio.** Annex-B existe apenas dentro do remetente. Fronteiras de NAL explícitas significam que fragmentar em datagramas não exige varrer start codes nem tratar start code partido na borda.

**Duas camadas.** O remetente codifica **1080p (~4 Mbps)** e **540p (~1,5 Mbps)** em paralelo. Ninguém é rebaixado por causa do pior espectador: o relay decide **por espectador**, com feedback de frames recebidos/decodificados, perda e jitter, e a troca acontece sempre em fronteira de IDR. Se só houver uma sessão de encoder (limite de NVENC em placa de consumidor), sobe uma camada só — modo suportado, não falha.

| Camada | Resolução | Bitrate | Papel |
|---|---|---|---|
| cheia | 1920×1080 @ 30 | ~4 Mbps | padrão |
| meia | 960×540 @ 30 | ~1,5 Mbps | rede apertada |

Os 4 Mbps da camada cheia ficam **abaixo** do teto de 5,6 Mbps do breakpoint 1080p30 porque o egress do relay soma: ~4 Mbps × N espectadores.

**Header em claro, payload cifrado.** O relay precisa rotear e cachear sem ler a tela. Cada datagrama leva versão, tipo (`0`/`1`/`2`), camada, flags, sessão, sequência de frame, índice e total de fragmentos, e timestamp de 90 kHz — ~20 bytes em claro — e o payload autenticado com esse header como AAD, para que ninguém altere `kind`, sequência ou timestamp sem invalidar o payload. Datagrama de mídia: ≤ 1200 bytes de payload.

**Entrada.** O link é `https://relay/s/<id>#<segredo>`: o segredo vive no fragmento da URL, nunca chega ao servidor, e uma página mínima redireciona para `screenshare://join#<segredo>`. Handshake Noise com PSK (`snow`) + ECDH por espectador — o segredo **autentica** a chave, não é a chave, então tráfego gravado antes de um vazamento de link continua inútil. Chave de grupo por transmissão, embrulhada com a pública de cada espectador aprovado.

O espectador digita um mini username; **público** = o host aprova sozinho, **privado** = o host clica. O modo é do host e trocável ao vivo — o relay nunca sabe qual é, e não tem poder de admitir ninguém por conta própria.

**Entrada no meio do fluxo.** Três peças: IDR periódico, cache de `avcC` + último IDR por camada no relay, e `request_keyframe()` — já ligado ao preview local via comando Tauri `request_keyframe`.

**Modelo de ameaça.** Relay honesto-mas-curioso: não decifra mídia nem controle, não forja aprovação e não altera header. O que ele ainda pode: negar serviço, descartar tráfego, forçar um espectador para a camada de baixo e observar metadados (quem fala com quem, quando, por quanto tempo, com que bitrate).

## Como medir

Cada segundo, o backend imprime duas linhas (e envia a telemetria para o HUD no canto superior esquerdo do preview). A primeira é o throughput; a segunda é o diagnóstico.

```
fps: 58.4 | bitrate: 8446 kbps | resize: 0.0 ms | yuv: 1.7 ms | encode: 0.7 ms | compressão: 420:1 | ocupação: 14% | skip: 1 | drop: 0
  1920x1080 | espera p50 13.8 p95 19.4 max 24.7 | proc p50 2.6 p95 3.9 max 6.2 | send p50 0.04 p95 0.08 | parse 0.01 pack 0.00 | pkt/frame 1.01 | capacidade ~385 fps | gargalo: captura | espera<5 2 5-15 35 15-25 21 25-40 0 >40 0
```

| Campo | O que significa |
|---|---|
| `ocupação` | `(resize + yuv + encode) / janela`. É a utilização da thread de encode — **não** inclui espera, IPC nem packager |
| `espera p50` | tempo parado, bloqueado esperando o próximo frame |
| `proc p50` | tempo processando o frame, do `recv` até o `send` terminar |
| `send p50` | custo do IPC para o WebView |
| `capacidade` | `1000 / proc_p50` — quantos fps o loop faria se a captura não parasse |
| `gargalo` | `espera > proc` → **captura**; senão → **consumo** |
| `espera<5 … >40` | histograma da espera, em ms. Espera regular cai quase toda num bucket; espera aos trancos se espalha |
| `skip` | `send_frame` não devolveu pacote (pipeline assíncrono da GPU) |
| `drop` | frames descartados por `take_latest` ou `FramePacer` |

A leitura que importa: **`ocupação` baixa com `espera` alta não é desperdício, é o loop esperando frames que não existem.**

## Matriz de suporte (Windows & Linux · NVIDIA & AMD)

| SO | GPU | Captura | Encoder primário | Fallback |
|---|---|---|---|---|
| **Windows** | NVIDIA | DXGI Desktop Duplication (multi-adaptador) | `h264_nvenc` (NV12) | `h264_mf` → `openh264` |
| **Windows** | AMD | DXGI Desktop Duplication (multi-adaptador) | `h264_amf` (NV12) | `h264_mf` → `openh264` |
| **Linux (Wayland)** | NVIDIA | `xdg-desktop-portal` + PipeWire nativo | `h264_nvenc` (NV12) | `openh264` |
| **Linux (Wayland)** | AMD | `xdg-desktop-portal` + PipeWire nativo | `h264_vaapi` (DRM/NV12→VAAPI) | `h264_amf` → `openh264` |
| **Linux (X11)** | NVIDIA | X11 MIT-SHM (`XShmGetImage`) | `h264_nvenc` (NV12) | `openh264` |
| **Linux (X11)** | AMD | X11 MIT-SHM (`XShmGetImage`) | `h264_vaapi` (DRM/NV12→VAAPI) | `h264_amf` → `openh264` |

## Limitações conhecidas

1. **Uma camada só.** Ainda há um `Converter` e um encoder por sessão; duas camadas simultâneas (1080p/540p) entram na fase 2.
2. **Não há rede.** Sem relay, sem QUIC, sem cifra — o design existe, o código ainda não.
3. **Preview no monitor capturado fecha um loop.** Se a janela do app estiver na tela que está sendo capturada, o único motivo para a tela mudar é o próprio preview — e o fps passa a ser `1/latência do pipeline`. Regra de ouro: **capture um monitor, mostre o preview em outro.**
4. **Wayland DMA-BUF zero-copy.** A captura Wayland atual usa `MemFd` sem byte-swap escalar e respeitando stride (o que já sustenta 1080p60 em fontes 1080p com folga). Em compositores sob fonte 4K/ultrawide, importar DMA-BUF direto em VA-API/CUDA ainda pode reduzir o custo do compositor no futuro.

## Como rodar

### Linux (Ubuntu / Debian)

Instale Rust, Node/pnpm, libs de desenvolvimento do FFmpeg 6.1, Tauri/WebKitGTK, PipeWire e VA-API (para GPUs AMD/Intel):

```bash
sudo apt-get update && sudo apt-get install -y \
  pkg-config libclang-dev \
  libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libavdevice-dev libavfilter-dev \
  libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev \
  libpipewire-0.3-dev libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev libva-dev mesa-va-drivers

pnpm install
pnpm tauri dev
```

- **NVIDIA no Linux:** requer driver proprietário NVIDIA instalado (`libnvidia-encode.so`).
- **AMD no Linux:** requer `mesa-va-drivers` e permissão no grupo `render`/`video` para `/dev/dri/renderD*` (`vainfo` deve listar `VAProfileH264Main` com `VAEntrypointEncSlice`).
- **Wayland:** ao iniciar o compartilhamento, o portal (`xdg-desktop-portal`) abre a escolha de monitor/janela.

### Windows (10 / 11 · NVIDIA e AMD)

Pré-requisitos: Rust (toolchain MSVC), Node/pnpm, LLVM/Clang (para `bindgen` do `ffmpeg-sys-next`) e um pacote **FFmpeg 6.1 shared** (ex.: `ffmpeg-n6.1-latest-win64-gpl-shared-6.1` ou `lgpl-shared` de [BtbN/FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds/releases) ou `gyan.dev`).

```powershell
# 1. Extraia o FFmpeg 6.1 shared (que contém bin/, include/, lib/) em C:\ffmpeg
# 2. Configure as variáveis de ambiente:
$env:FFMPEG_DIR = "C:\ffmpeg"
$env:PATH = "C:\ffmpeg\bin;$env:PATH"

# 3. Instale e execute:
pnpm install
pnpm tauri dev
```

- **NVIDIA no Windows:** driver GeForce/Studio atualizado (expõe `h264_nvenc`).
- **AMD no Windows:** driver AMD Software Adrenalin atualizado (expõe `h264_amf`, com fallback automático para `h264_mf`).

## Estrutura

```
src-tauri/src/
  capture.rs             abstração de captura, PixelFormat e FramePool
  capture/windows.rs     DXGI Desktop Duplication multi-adaptador (Windows)
  capture/linux_wayland.rs xdg-desktop-portal + PipeWire nativo (Wayland)
  capture/linux_x11.rs   XCB persistente + MIT-SHM (X11)
  capture/xcap_fallback.rs fallback genérico via xcap
  streaming.rs           loop captura→conversão→encode→envio, pacer e métricas
  conversions.rs         resize proporcional + BGRA/RGBA→NV12/I420 (BT.709)
  encoder.rs             trait VideoEncoder, PixelLayout, seleção de backend
  encoder/ffmpeg.rs      h264_nvenc / h264_amf / h264_vaapi / h264_qsv / h264_mf / videotoolbox
  encoder/h264.rs        openh264 (fallback CPU)
  bitstream.rs           Annex-B → Access Units → AVCC + avcC
  packager.rs            avcC sob demanda, contrato de fio (0/1/2/3)
  monitors.rs            listagem de monitores (com fallback Wayland puro)
  commands.rs            start_share / stop_share / request_keyframe / available_monitors / available_encoders

src/
  components/ShareScreen.tsx     seleção de monitor e qualidade (até 1080p60)
  components/ScreenShareView.tsx WebCodecs + rAF + recuperação de keyframe + HUD
  utils/codec.ts                 avcC → string avc1.PPCCLL

docs/superpowers/specs/
  2026-11-22-camada-de-rede-design.md   design da camada de rede
```

A camada de rede entra como membro de workspace: um crate de protocolo compartilhado (header, mensagens de controle, cripto) e um crate do relay, para que as duas pontas não tenham duas definições do mesmo header.

## Documentação

- [`docs/superpowers/specs/2026-11-22-camada-de-rede-design.md`](docs/superpowers/specs/2026-11-22-camada-de-rede-design.md) — fonte de verdade para a camada de rede: relay, QUIC, AVCC no fio, duas camadas, cifra, entrada, entrada no meio do fluxo e modelo de ameaça.

## Roadmap

**Fase 1 — local**

1. ✅ **PTS real** (`time_base = 1/1_000_000`, timestamp por frame) e `fps` do encoder amarrado à taxa real.
2. ✅ **Seletor de qualidade** (`720p30`, `720p60`, `1080p30`, `1080p60`) ligado ao backend + `FramePacer`.
3. ✅ **Recuperação de keyframe**: `request_keyframe()` chamado automaticamente pelo preview em atraso ou erro do decoder.
4. ✅ **Desenho em `requestAnimationFrame`** no frontend com probe de decode por hardware e HUD de telemetria.
5. ✅ **Captura nativa Windows + Linux** (DXGI multi-adaptador, X11 MIT-SHM, Wayland PipeWire nativo sem byte-swap + `FramePool`) e suporte completo a **NVIDIA (`h264_nvenc`) e AMD (`h264_amf` / `h264_vaapi` / `h264_mf`)**.

**Fase 2 — rede**

6. Crate de protocolo + relay (QUIC/datagramas, header, cache de config/IDR).
7. Duas camadas (1080p/540p) e troca por espectador em fronteira de IDR.
8. Noise/PSK, chave de grupo e entrada por link com modo público/privado.
9. Áudio (Opus, 20 ms, ~48 kbps, mesma chave de grupo e nonce separado).
