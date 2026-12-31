#!/usr/bin/env bash
# install.sh — instalador oficial do Delonix Runtime.
#
#   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash
#
# This script installs a PUBLISHED release: the signed `delonix` binary, its
# companion binaries, and the runtime tools and host configuration they need.
# It never compiles and needs no toolchain. Building and installing from a
# source checkout is the Makefile's job (`make bootstrap`, `make build`,
# `make install`).
#
# ON A MAC this same command installs the signed macOS client instead: one binary,
# with no package manager and no host configuration, because the engine runs in a
# Linux guest there (ADR-0036). Only --user, --version, --uninstall, --print-plan
# and --insecure-skip-signature mean anything on it; the others are refused by
# name. Windows has its own installer, install.ps1.
#
# RUNTIME ONLY: this installer no longer touches editors. The VS Code extension
# (developer convenience, not a runtime dependency) has its own installer:
#   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-vscode.sh | bash
#
# Objectivo: um utilizador SEM experiência de sysadmin acaba com uma instalação
# 100% funcional para CORRER containers e VMs — binário + as dependências de
# runtime + a configuração de host que o modo rootless exige (subuid/subgid,
# AppArmor). Nada de passos manuais nem workarounds; tudo o que o motor invoca
# em runtime é instalado pelo gestor de pacotes da distro.
#
# DUAS AUDIÊNCIAS, DOIS INSTALADORES
#
#   install.sh      quem CORRE: binário assinado, rede rootless, subuid/subgid,
#                   AppArmor, delegação de cgroup, VMs pelo Cloud Hypervisor
#                   (o backend que o motor prefere) com os seus dois firmwares,
#                   qemu-img, cloud-localds, completion e manpages.
#   install-dev.sh  quem CONSTRÓI o Delonix ou imagens de VM: tudo o de cima
#                   MAIS libguestfs, dhclient, o chmod do kernel, um passt
#                   actual, libvirt como backend de recurso, delonix-cri, GPU,
#                   tuning de kernel e tcpdump. É um invólucro: corre este
#                   mesmo ficheiro com `--dev`, para que a maquinaria (detecção
#                   de distro, pkg_install, verificação de assinatura) viva num
#                   sítio só.
#
# A fronteira não é estética: medido num Ubuntu 24.04 já instalado, a linha
# `apt-get install -y -qq libvirt-daemon-system` levou 4 min 54 s — e o libvirt
# é o backend de RECURSO, que uma instalação com Cloud Hypervisor nem usa.
# `--print-plan` diz exactamente o que vai ser feito, sem fazer nada.
#
# Distros suportadas (detecção por ID/ID_LIKE do /etc/os-release):
#   apt    — Debian, Ubuntu e derivados (Mint, Zorin, Pop!_OS, ...)
#   dnf    — Fedora, RHEL, CentOS Stream, Rocky, AlmaLinux
#   zypper — openSUSE Leap/Tumbleweed, SLES
#   pacman — Arch, Manjaro, EndeavourOS
#
# Flags:
#   --dev          o conjunto de quem desenvolve/constrói: liga --with-libvirt,
#                  --with-tune, --with-gpu, --with-netcapture,
#                  --with-image-build, --with-cri, e volta a PERGUNTAR o
#                  desempenho. É o que o install-dev.sh corre.
#   --print-plan   imprime o que ia instalar neste host e SAI, sem tocar em nada.
#   --no-vm        não instala as dependências de VMs (cloud-hypervisor,
#                  qemu-img, cloud-localds)
#   --with-libvirt instala o backend de RECURSO (libvirt + qemu-system). Fora
#                  por omissão: o motor prefere o Cloud Hypervisor, e este
#                  bloco é o mais caro do instalador (minutos de apt).
#   --vm-provider <libvirt|cloud-hypervisor>
#                  pin the node's default VM provider in providers.yaml
#                  (ADR-0054) when that file does not exist yet. OMITTED by
#                  default: no defaultProvider is written, so the engine
#                  auto-detects (native-VMM-first — Cloud Hypervisor when it can
#                  boot the image, else libvirt). An existing file is never
#                  rewritten.
#   --with-tune    aplica o tuning de kernel (sysctls/módulos). Fora por
#                  omissão desde 2026-12-05: corrige problemas de ESCALA que
#                  um posto de trabalho não tem.
#   --no-tune      desliga-o outra vez (útil depois de --dev).
#   --with-gpu     configura aceleradores (CDI da NVIDIA, grupo render). Fora
#                  por omissão; num host sem GPU não faz nada de todo o modo.
#   --no-gpu       desliga-o outra vez (útil depois de --dev).
#   --with-netcapture
#                  instala o tcpdump, que `delonix net capture` precisa. É
#                  diagnóstico: fora por omissão.
#   --no-binary    só dependências/configuração (usa um binário já instalado)
#   --with-cri     instala também o delonix-cri (nó Kubernetes)
#   --low-ports    permite publicar portas <1024 (ex.: 80/443) sem root.
#   --with-image-build
#                  instala o que CONSTRUIR imagens VM exige (libguestfs) e
#                  torna /boot/vmlinuz-* legivel. Ver a seccao dedicada: o
#                  chmod baixa uma fronteira de seguranca do host.
#   --production   tuning de ESCALA para um no de producao (conntrack, ARP,
#                  portas efemeras, fds, pids). Ver a seccao dedicada.
#   --performance  máximo desempenho SEM perguntar: modo performance do CPU
#                  (governor + EPP + perfil de energia), THP em madvise +
#                  irqbalance, e o timer de GC do disco. Por omissão o
#                  instalador não aplica NEM pergunta nada disto (mexer no
#                  governor do CPU de quem só quer correr um container não é
#                  dele); com --dev volta a perguntar cada ponto (Enter = sim).
#   --no-performance  não aplica nem pergunta nada disto.
#   --no-delegate  NÃO escreve o drop-in de delegação de cgroup (ver abaixo).
#                  NÃO é o default — ver a secção "portas privilegiadas" abaixo.
#   --insecure-skip-signature
#                  NÃO verificar a assinatura da release. Só para depurar ou
#                  para uma release antiga sem assinatura. Perde a única
#                  garantia de que o binário veio mesmo de nós.
#   --user         binário em ~/.local/bin em vez de /usr/local/bin
#   --uninstall    remove os binários do Delonix; PRESERVA o estado por omissão
#                  (containers, imagens, volumes, segredos). Honra --user.
#   --purge        com --uninstall, remove TAMBÉM o estado e a config
#                  (/var/lib/delonix, /etc/delonix e o estado rootless de quem
#                  corre o script, ~/.local/share/delonix; com --user, só este).
#   --version vX   versão específica (default: latest)
#
# Porquê cada dependência (a lição veio de instalações reais que falharam):
#   slirp4netns   — rede user-mode; sem ele, `run -p` morre com ENOENT.
#   uidmap        — newuidmap/newgidmap (setuid); sem eles o userns só mapeia
#                   1 uid e qualquer imagem com utilizador não-root (nginx,
#                   postgres, ...) morre em chown() com EINVAL.
#   nftables      — firewall/DNAT da SDN (`nft -f -`).
#   iproute2      — `ip` (veth/bridge/netns da SDN).
#   conntrack     — limpeza de ligações ao despublicar portas.
#   VMs: cloud-hypervisor (o backend preferido, binário estático pinado + os
#                   dois firmwares), qemu-img (discos overlay), cloud-localds
#                   (seed ISO do cloud-init). O libvirt+qemu-system é o
#                   fallback, e só com --with-libvirt/--dev.
# ---------------------------------------------------------------------------
# bash, e não `sh`. Este bloco é POSIX de propósito: tem de correr ATÉ no shell
# errado, e tem de vir ANTES do `set -euo pipefail` logo abaixo.
#
# Porquê: `pipefail` não existe no dash, que é o /bin/sh do Debian e do Ubuntu.
# Quem escreva `curl … | sh` em vez de `| bash` lê isto e mais nada:
#
#     sh: 77: set: Illegal option -o pipefail
#     curl: (23) Failure writing output to destination
#
# Um número de linha, o nome de uma opção, e um erro do curl que fala de
# escrita — nenhuma das três palavras diz «usa o bash». E o `(23)` é só o curl
# a escrever para um tubo que já fechou, o que faz a falha parecer de rede.
# Medido a 2026-12-05, num Ubuntu 24.04, a seguir uma instrução que dizia `sh`.
#
# Não há cá re-exec: o script vem no stdin (é esse o ponto do `curl …|`), pelo
# que não há ficheiro para o bash reabrir. Resta dizer a frase certa.
# ---------------------------------------------------------------------------
if [ -z "${BASH_VERSION:-}" ]; then
  echo "install.sh: this installer needs bash (it uses 'set -o pipefail', which /bin/sh on Debian and Ubuntu does not have)." >&2
  echo "install.sh: pipe it into bash instead of sh:" >&2
  echo "  curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash -s -- <options>" >&2
  exit 1
fi

set -euo pipefail

# ---------------------------------------------------------------------------
# TUDO o que se segue está dentro de `{ ... }` — a chaveta final está no fim do
# ficheiro. NÃO é decoração: o uso documentado é `curl … | bash`, e o bash
# EXECUTA À MEDIDA QUE LÊ. Sem esta chaveta, uma transferência cortada a meio
# (rede a cair, proxy a truncar) executa METADE do instalador — e esta metade
# instala pacotes com sudo, acrescenta a /etc/subuid, escreve perfis AppArmor e
# ficheiros em /etc/sysctl.d. Um host meio-configurado, sem um único erro.
# Com a chaveta, o bash tem de ler até ao `}` antes de executar seja o que for:
# um ficheiro truncado morre em "syntax error: unexpected end of file" e NADA
# corre. Verificado empiricamente, não assumido.
# ---------------------------------------------------------------------------
{

REPO="ngolacloud/delonix"
# Chave PÚBLICA minisign das releases oficiais (só a linha base64, sem o
# comentário). É a raiz de confiança do instalador: o SHA256SUMS é assinado em
# CI com a privada correspondente, que nunca sai do secret do repositório.
#
# PORQUE ISTO EXISTE: verificar o binário contra um SHA256SUMS descarregado da
# MESMA URL prova só que a transferência não corrompeu — não prova quem o
# produziu. Quem consiga publicar uma release adulterada publica também o
# SHA256SUMS a condizer, e a verificação passa. Com a assinatura, forjar exige
# a chave privada.
#
# LIMITE HONESTO: isto protege os BINÁRIOS. O próprio install.sh, quando corrido
# por `curl … | bash`, é executado sem verificação — a sua autenticidade depende
# do TLS e do GitHub. Para fechar também esse elo, descarrega-o primeiro e
# confere-o contra o SHA256SUMS assinado antes de o correr (ver README).
MINISIGN_PUBKEY="RWSiOqlKAnVVB+pJLQxgYHq/kdN6RbBQdlL5gOcZ6H/xkwSAPIqTo+GB"
VERSION="latest"
WITH_VM=1
# The node's default VM provider (ADR-0054). Empty by default: the installer
# does NOT pin a `defaultProvider` in providers.yaml, so the engine's
# native-VMM-first heuristic decides per VM (Cloud Hypervisor when it can boot
# the image — /dev/kvm + EDK2 firmware — otherwise libvirt). `--vm-provider`
# pins one explicitly.
VM_PROVIDER=""
# Delegação de cgroup ligada POR OMISSÃO: sem ela `-m`/`--cpus`/`--pids-limit`
# são silenciosamente inertes e um nó Kubernetes nem arranca. Instalar um motor
# de containers cujos limites não pegam é entregar metade do produto.
WITH_DELEGATE=1
# ---------------------------------------------------------------------------
# O QUE ESTE INSTALADOR FAZ POR OMISSÃO, e porque é tão pouco
#
# Até 2026-12-05 era tudo ao contrário: `WITH_VM`, `WITH_TUNE` e `WITH_GPU`
# vinham a 1 e optáva-se por SAIR. O resultado medido num Ubuntu 24.04 já
# instalado: a linha `apt-get install -y -qq libvirt-daemon-system` levou
# 4 min 54 s (12:15:16 → 12:20:10 no /var/log/apt/history.log) — e era só uma
# ACTUALIZAÇÃO. Quem só quer correr um container esperava por um stack de
# virtualização inteiro, mais sysctls do kernel, mais a configuração de GPU,
# mais três perguntas de desempenho.
#
# Agora a linha é a audiência, não a flag:
#
#   install.sh      CORRER coisas: o binário, rede rootless, subuid, AppArmor,
#                   delegação de cgroup, e VMs pelo Cloud Hypervisor — que é o
#                   backend que o motor PREFERE (um binário estático pinado e
#                   dois firmwares, ~3 downloads pequenos).
#   install-dev.sh  CONSTRUIR e desenvolver: imagens de VM (libguestfs,
#                   dhclient, chmod do kernel, passt actual), libvirt como
#                   backend de recurso, delonix-cri, GPU, tuning de kernel,
#                   tcpdump, e os modos --production/--performance.
#
# O `--dev` liga esse conjunto todo de uma vez, e é o que o install-dev.sh usa:
# há UM ficheiro com a maquinaria toda (detecção de distro, pkg_install,
# verificação de assinatura, sudo), não dois a divergir.
# ---------------------------------------------------------------------------
# O libvirt é o backend de RECURSO (o motor tenta o Cloud Hypervisor primeiro),
# e é o bloco mais caro do instalador: qemu-system-x86 + libvirt-daemon-system.
# Opt-in, por isso.
WITH_LIBVIRT=0
WITH_TUNE=0
# Fase de aceleradores: inerte num host sem GPU, mas num host COM GPU instala o
# nvidia-container-toolkit — ver a seccao "aceleradores" mais abaixo, que tem
# tres estados e nao dois.
WITH_GPU=0
# tcpdump, para `delonix net capture`. Sem ele o comando recusa com uma
# mensagem que o nomeia, em vez de falhar a meio.
WITH_NETCAPTURE=0
WITH_BINARY=1
WITH_CRI=0
PRINT_PLAN=0
USER_INSTALL=0
UNINSTALL=0
PURGE=0
LOW_PORTS=0
WITH_IMAGE_BUILD=0
PRODUCTION=0
# ask = perguntar (Enter = sim) · 1 = --performance · 0 = --no-performance
# 0 por omissão: perguntar três vezes é atrito, e um instalador de utilizador
# final não deve mexer no governor do CPU sem que alguém o peça. O `--dev`
# volta a pôr `ask`.
PERFORMANCE=0
SKIP_SIG=0

# `command -v` falha para binários de admin (/usr/sbin) quando o PATH do
# utilizador não os inclui (Debian) — mas o delonix invoca-os pelo PATH do
# processo, e o dos serviços/sudo inclui sbin. Procurar lá também.
has_cmd() { command -v "$1" >/dev/null 2>&1 || [ -x "/usr/sbin/$1" ] || [ -x "/sbin/$1" ]; }

# Output na MESMA gramática do `delonix cluster apply` (ver cmd/cluster.rs):
#   install/delonix: a preparar o host...
#   [deps] slirp4netns: já satisfeito (SKIP)
#   [deps] uidmap: a instalar... OK
#   install/delonix: pronto
# Cores só nos estados (OK/SKIP/AVISO/ERRO); desligadas fora de um tty.
if [ -t 1 ]; then
  C_OK=$'\033[1;32m'; C_SKIP=$'\033[2m'; C_WARN=$'\033[1;33m'; C_ERR=$'\033[1;31m'; C_0=$'\033[0m'
else
  C_OK=""; C_SKIP=""; C_WARN=""; C_ERR=""; C_0=""
fi
# Limpeza única no EXIT: TMP (se criado) + repor o cursor que o spin esconde.
CLEANUP_TMP=""
cleanup() {
  [ -n "$CLEANUP_TMP" ] && rm -rf "$CLEANUP_TMP"
  [ -t 1 ] && printf '\033[?25h'
  return 0
}
trap cleanup EXIT

msg()   { printf 'install/delonix: %s\n' "$*"; }
step()  { printf '[%s] %s: %s\n' "$1" "$2" "$3"; }                    # estado neutro
skip()  { printf '[%s] %s: %salready satisfied (SKIP)%s\n' "$1" "$2" "$C_SKIP" "$C_0"; }
stepok(){ printf '[%s] %s: %sOK%s\n' "$1" "$2" "$C_OK" "$C_0"; }
warn()  { printf '%swarning%s %s\n' "$C_WARN" "$C_0" "$*" >&2; }
die()   { printf '%serror%s %s\n' "$C_ERR" "$C_0" "$*" >&2; exit 1; }

# write_providers_config <path> <default-provider> <privilege-prefix>
# Writes the node's providers file (ADR-0054) ONLY if it does not exist: a file
# the operator already has — written by hand or by their provisioning — is
# never rewritten. `set -C` (noclobber) makes the shell refuse an existing path
# at the moment of writing, symlink included, not just in the test before it.
# An EMPTY <default-provider> pins nothing: no `defaultProvider` line is written,
# both local compute backends are declared, and the engine auto-detects per VM
# (native-VMM-first). A non-empty one pins that provider as the default.
# Returns 0 when it wrote, 3 when the file was already there, 1 on failure.
write_providers_config() {
  _pc_path="$1"; _pc_provider="$2"; _pc_priv="$3"
  if [ -e "$_pc_path" ] || [ -L "$_pc_path" ]; then return 3; fi
  $_pc_priv mkdir -p "$(dirname "$_pc_path")" || return 1
  if [ -n "$_pc_provider" ]; then
    _pc_default_line="defaultProvider: $_pc_provider"
    _pc_providers_block="$(printf '%s\n' "providers:" "  - type: $_pc_provider")"
  else
    # No pin: the engine auto-detects (Cloud Hypervisor when it can boot, else
    # libvirt). Declare both local compute backends; the engine uses whichever
    # is actually available on this host.
    _pc_default_line="# defaultProvider omitted: the engine auto-detects (native-VMM-first)."
    _pc_providers_block="$(printf '%s\n' "providers:" "  - type: cloud-hypervisor" "  - type: libvirt")"
  fi
  printf '%s\n' \
    "# The node's VM providers (ADR-0054), written by install.sh. A later install" \
    "# never rewrites this file. To add a Proxmox VE node, append an entry:" \
    "#   - type: proxmox" \
    "#     url: https://<node>:8006" \
    "#     node: <node name>" \
    "#     auth: { tokenId: 'user@realm!token', tokenSecretFile: /etc/delonix/proxmox.token }" \
    "apiVersion: config.delonix.io/v1" \
    "$_pc_default_line" \
    "$_pc_providers_block" \
    | $_pc_priv sh -c 'set -C; cat > "$1"' _ "$_pc_path" 2>/dev/null
  _pc_rc=$?
  if [ "$_pc_rc" -ne 0 ]; then
    [ -e "$_pc_path" ] && return 3
    return 1
  fi
  $_pc_priv chmod 0644 "$_pc_path" || return 1
  return 0
}

# Pergunta sim/não com o DEFAULT sim (Enter = sim): `ask_yn <pergunta>` → 0 = sim.
# Lê do /dev/tty e não do stdin, porque `curl … | bash` põe o script no stdin.
# Sem terminal nenhum (CI, ssh sem tty) a resposta é NÃO: o instalador não altera
# o governor do CPU de uma máquina sem ninguém para dizer que sim. Quem quer isso
# sem perguntas escreve --performance.
ask_yn() {
  local ans=""
  case "$PERFORMANCE" in 1) return 0 ;; 0) return 1 ;; esac
  if ! { : </dev/tty; } 2>/dev/null; then
    warn "no terminal to ask: \"$1\" — skipped (pass --performance to accept without asking)"
    return 1
  fi
  printf '%s [Y/n] ' "$1" >/dev/tty
  read -r ans </dev/tty || ans=""
  case "$ans" in [nN]|[nN][oO]|[nN][aA][oO]|não) return 1 ;; *) return 0 ;; esac
}

# Corre um comando com um SPINNER animado na linha do passo (só em tty; em
# pipe/CI degrada para a linha estática de sempre). O comando corre em
# background no MESMO shell (funções e variáveis visíveis); devolve o rc dele.
#   spin <fase> <nome> <texto-em-curso> <cmd...>
SPIN_FRAMES=('⠋' '⠙' '⠹' '⠸' '⠼' '⠴' '⠦' '⠧' '⠇' '⠏')
spin() {
  local phase="$1" name="$2" doing="$3"; shift 3
  if [ ! -t 1 ]; then
    step "$phase" "$name" "$doing"
    "$@"
    return $?
  fi
  "$@" &
  local pid=$! i=0
  printf '\033[?25l'
  while kill -0 "$pid" 2>/dev/null; do
    printf '\r\033[K[%s] %s: %s %s' "$phase" "$name" "$doing" "${SPIN_FRAMES[i % 10]}"
    i=$((i + 1))
    sleep 0.1
  done
  local rc=0
  wait "$pid" || rc=$?
  printf '\r\033[K\033[?25h'
  return $rc
}

# ---------------------------------------------------------------------- macOS
# The host client, not the engine: one signed binary, nothing else touched.
MACOS_ASSET="delonix-aarch64-macos"
# macOS ships no minisign. The official build, pinned by digest: the same one the
# release workflow signs with, only for this platform.
MINISIGN_MAC_URL="https://github.com/jedisct1/minisign/releases/download/0.12/minisign-0.12-macos.zip"
MINISIGN_MAC_SHA="89000b19535765f9cffc65a65d64a820f433ef6db8020667f7570e06bf6aac63"

# Refused by name BEFORE anything happens: these flags configure a Linux host, and
# accepting one here would report success for something never done.
macos_check_flags() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --version) [ $# -gt 1 ] && shift ;;
      --user|--uninstall|--print-plan|--insecure-skip-signature|-h|--help) ;;
      --purge) die "--purge does not apply on macOS: the state lives in the guest. Delete it with \`delonix machine rm\` BEFORE uninstalling" ;;
      *) die "$1 configures a Linux host and does nothing on macOS (see --help)" ;;
    esac
    shift
  done
}

macos_minisign() { # prints the path of a usable minisign
  if command -v minisign >/dev/null 2>&1; then
    command -v minisign
    return 0
  fi
  mkdir -p "$TMP/minisign" || return 1
  curl -fsSL -o "$TMP/minisign.zip" "$MINISIGN_MAC_URL" || return 1
  echo "$MINISIGN_MAC_SHA  $TMP/minisign.zip" | shasum -a 256 -c - >/dev/null 2>&1 || return 1
  unzip -q -o "$TMP/minisign.zip" minisign -d "$TMP/minisign" || return 1
  chmod 0755 "$TMP/minisign/minisign"
  echo "$TMP/minisign/minisign"
}

install_macos() {
  local bin_dir priv="" base ms want got
  # `uname -m` answers x86_64 to a process translated by Rosetta, on a Mac that
  # can run the client perfectly well.
  if [ "$(uname -m)" != arm64 ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" != 1 ]; then
    die "the macOS client is published for Apple Silicon only. On an Intel Mac, build it from a source checkout: make build && make install"
  fi
  if [ "$USER_INSTALL" = 1 ]; then bin_dir="$HOME/.local/bin"; else bin_dir="/usr/local/bin"; fi

  if [ "$PRINT_PLAN" = 1 ]; then
    echo "macOS: would download $MACOS_ASSET ($VERSION), verify its signature and install it as $bin_dir/delonix"
    return 0
  fi
  if [ "$USER_INSTALL" != 1 ] && [ "$(id -u)" -ne 0 ]; then
    command -v sudo >/dev/null 2>&1 || die "writing to $bin_dir needs root — use --user to install in ~/.local/bin"
    priv="sudo"
  fi

  if [ "$UNINSTALL" = 1 ]; then
    [ -e "$bin_dir/delonix" ] || die "no delonix in $bin_dir (installed with --user? pass --user here too)"
    $priv rm -f "$bin_dir/delonix" || die "could not remove $bin_dir/delonix"
    stepok uninstall "removed $bin_dir/delonix"
    msg "guests and their data were kept in ~/.local/share/delonix/machines"
    return 0
  fi

  if [ "$VERSION" = latest ]; then
    base="https://github.com/$REPO/releases/latest/download"
  else
    base="https://github.com/$REPO/releases/download/$VERSION"
  fi
  TMP=$(mktemp -d) || die "could not create a temporary directory"
  CLEANUP_TMP="$TMP"
  step binary delonix "downloading ($VERSION, macOS arm64)..."
  curl -fsSL -o "$TMP/SHA256SUMS" "$base/SHA256SUMS" \
    || die "could not download SHA256SUMS — check the network and that the release exists"

  if [ "$SKIP_SIG" = 1 ]; then
    warn "signature verification SKIPPED (--insecure-skip-signature) — you are trusting whatever the network served"
  else
    curl -fsSL -o "$TMP/SHA256SUMS.minisig" "$base/SHA256SUMS.minisig" \
      || die "this release has no signature (SHA256SUMS.minisig) — nothing was installed"
    ms=$(macos_minisign) || die "could not get minisign to verify the release signature — nothing was installed"
    "$ms" -V -P "$MINISIGN_PUBKEY" -m "$TMP/SHA256SUMS" >/dev/null 2>&1 \
      || die "SIGNATURE verification FAILED for SHA256SUMS — this release was NOT signed by the delonix key. Do not install. Report it at https://github.com/$REPO/security"
    step binary signature "minisign verified (SHA256SUMS)"
  fi

  want=$(awk -v f="$MACOS_ASSET" '$2 == f { print $1 }' "$TMP/SHA256SUMS")
  [ -n "$want" ] || die "release $VERSION has no macOS client (the first one that has it is v0.3.0)"
  curl -fL --progress-bar -o "$TMP/delonix" "$base/$MACOS_ASSET" || die "could not download $MACOS_ASSET"
  got=$(shasum -a 256 "$TMP/delonix" | awk '{ print $1 }')
  [ "$got" = "$want" ] || die "SHA256 verification FAILED for $MACOS_ASSET — corrupted or tampered download, nothing was installed"
  step binary delonix "sha256 verified ($MACOS_ASSET)"

  chmod 0755 "$TMP/delonix"
  "$TMP/delonix" --version >/dev/null 2>&1 \
    || die "the downloaded client does not start on this Mac (macOS 13 or newer is needed) — nothing was installed"
  # Beside the destination and then renamed: writing over a signed Mach-O in place
  # leaves the kernel's cached signature behind and the next run is killed. A
  # running guest keeps the old file.
  $priv mkdir -p "$bin_dir" \
    && $priv cp "$TMP/delonix" "$bin_dir/.delonix.new" \
    && $priv chmod 0755 "$bin_dir/.delonix.new" \
    && $priv mv -f "$bin_dir/.delonix.new" "$bin_dir/delonix" \
    || die "could not write to $bin_dir (use --user to install in ~/.local/bin without root)"
  stepok binary "delonix -> $bin_dir/delonix"

  case ":$PATH:" in
    *":$bin_dir:"*)
      got=$(command -v delonix || true)
      [ "$got" = "$bin_dir/delonix" ] || warn "another delonix comes first in PATH: $got"
      ;;
    *) warn "$bin_dir is not in PATH. Add it: echo 'export PATH=\"$bin_dir:\$PATH\"' >> ~/.zprofile" ;;
  esac
  msg "next: delonix machine doctor, then delonix machine init"
}

# A here-document and not this file's own comments: those are 500 lines of notes,
# and with `curl … | bash -s -- --help` there is no file to read them from (#1772).
usage() {
  cat <<'USAGE'
install.sh — installs a published release of Delonix and what it needs to run.

  curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install.sh | bash
  curl -fsSL …/install.sh | bash -s -- [FLAGS]

On a Mac it installs the signed client, and only --user, --version, --uninstall,
--print-plan and --insecure-skip-signature apply.

What to install
  --version vX.Y.Z   a specific release (default: the latest)
  --user             the binary in ~/.local/bin instead of /usr/local/bin
  --no-binary        only the dependencies and the host configuration
  --no-vm            without what VMs need (cloud-hypervisor, qemu-img, cloud-localds)
  --with-libvirt     the fallback VM backend (libvirt and qemu-system)
  --vm-provider <libvirt|cloud-hypervisor>
                     the node's default VM provider (default: detected)
  --with-cri         delonix-cri, for a Kubernetes node
  --with-netcapture  tcpdump, for `delonix net capture`
  --with-image-build what building VM images needs; makes /boot/vmlinuz-* readable
  --with-gpu         accelerator setup (NVIDIA CDI, the render group); --no-gpu undoes it
  --dev              everything a developer of Delonix needs (what install-dev.sh runs)

Host settings
  --low-ports        publish ports from 80 up without root, for the whole host
  --with-tune        kernel limits for many containers (inotify, sysctls); --no-tune undoes it
  --production       limits for a loaded node (conntrack, ARP, ports, files, pids)
  --performance      CPU performance mode, THP, irqbalance and disk GC; --no-performance skips it
  --no-delegate      do not write the cgroup delegation drop-in

Other
  --print-plan       print what would be installed here, and change nothing
  --uninstall        remove the binaries and keep the state (honours --user)
  --purge            with --uninstall, remove the state and the configuration too
  --insecure-skip-signature
                     do not verify the release signature: debugging only
  -h, --help         this text
USAGE
}

[ "$(uname -s)" != Darwin ] || macos_check_flags "$@"

while [ $# -gt 0 ]; do
  case "$1" in
    --no-vm)      WITH_VM=0 ;;
    # --dev: o conjunto de quem CONSTRÓI e desenvolve. É isto que o
    # install-dev.sh corre, para que a maquinaria viva num ficheiro só.
    --dev)
      WITH_LIBVIRT=1
      WITH_TUNE=1
      WITH_GPU=1
      WITH_NETCAPTURE=1
      WITH_IMAGE_BUILD=1
      WITH_CRI=1
      PERFORMANCE=ask
      ;;
    --with-libvirt)   WITH_LIBVIRT=1 ;;
    --with-tune)      WITH_TUNE=1 ;;
    --with-gpu)       WITH_GPU=1 ;;
    --with-netcapture) WITH_NETCAPTURE=1 ;;
    # Diz o que ia fazer e sai, antes de tocar em nada. Existe porque a
    # pergunta «o que é que isto me vai instalar?» não tinha resposta sem
    # correr o instalador.
    --print-plan) PRINT_PLAN=1 ;;
    --vm-provider) shift; VM_PROVIDER="${1:?--vm-provider requires libvirt or cloud-hypervisor}" ;;
    --no-tune)    WITH_TUNE=0 ;;
    --no-gpu)     WITH_GPU=0 ;;
    --no-binary)  WITH_BINARY=0 ;;
    --with-cri)   WITH_CRI=1 ;;
    --low-ports)  LOW_PORTS=1 ;;
    --with-image-build) WITH_IMAGE_BUILD=1 ;;
    --production) PRODUCTION=1 ;;
    --performance) PERFORMANCE=1 ;;
    --no-performance) PERFORMANCE=0 ;;
    --no-delegate) WITH_DELEGATE=0 ;;
    --insecure-skip-signature) SKIP_SIG=1 ;;
    --user)       USER_INSTALL=1 ;;
    --uninstall)  UNINSTALL=1 ;;
    --purge)      PURGE=1 ;;
    --version)    shift; VERSION="${1:?--version requires an argument}" ;;
    -h|--help)    usage; exit 0 ;;
    *) die "unknown flag: $1 (see --help)" ;;
  esac
  shift
done

if [ "$(uname -s)" = Darwin ]; then
  install_macos
  exit 0
fi

# Refused here, before anything on the host is touched: a typo must not leave
# a providers.yaml naming a provider that does not exist. Empty = no --vm-provider
# was given, so no defaultProvider gets pinned (auto-detection); that is allowed.
case "$VM_PROVIDER" in
  "") ;;
  libvirt|cloud-hypervisor) ;;
  ch) VM_PROVIDER=cloud-hypervisor ;;
  *) die "--vm-provider must be libvirt or cloud-hypervisor, not '$VM_PROVIDER'" ;;
esac

# ---------------------------------------------------------------- pré-condições
case "$(uname -s)" in
  Linux) ;;
  MINGW*|MSYS*|CYGWIN*) die "on Windows, install from PowerShell: irm https://github.com/$REPO/releases/latest/download/install.ps1 | iex" ;;
  *) die "there is no Delonix build for $(uname -s) (only Linux, macOS and Windows)" ;;
esac
ARCH=$(uname -m)
case "$ARCH" in
  x86_64|aarch64) ;;
  arm64) ARCH=aarch64 ;; # some kernels/containers report arm64 for the same CPU
  *) die "no prebuilt binary for $ARCH yet (only x86_64 and aarch64). Build from a source checkout: make bootstrap && make install" ;;
esac

# O utilizador REAL (o script pode correr sob sudo já): é para ele que se
# configuram subuid/grupos, não para o root.
REAL_USER="${SUDO_USER:-$(id -un)}"
REAL_HOME=$(getent passwd "$REAL_USER" | cut -d: -f6)

if [ "$(id -u)" -eq 0 ]; then
  SUDO=""
else
  command -v sudo >/dev/null 2>&1 || die "this script needs root for packages/config — install sudo or run as root"
  SUDO="sudo"
fi
# A autenticação em si (`sudo -v`) NÃO corre aqui — ver a nota mais abaixo,
# a seguir ao download/instalação do binário. `--user` sem root nenhum é um
# caso de uso deliberado (só o binário, em ~/.local/bin) e não pode ficar
# refém de dependências que nem sequer vão ser tocadas.

# ------------------------------------------------------------------- uninstall
# The counterpart to the install: remove the binaries this script placed, and —
# only with --purge — the state and config. PRESERVES data by default, the same
# contract as an upgrade (an install.sh that could silently delete a node's
# containers/images/volumes/secrets would be the worst kind of footgun). Host
# config shared with the rest of the system (subuid/subgid, AppArmor, sysctls,
# the cgroup-delegation drop-in, libvirt) is NAMED, never auto-removed: it is not
# ours to decide the operator no longer wants it.
# Removes a state directory and answers whether it is gone. A rootless store
# holds files a container wrote, owned by the user's SUBUIDS, which the user
# cannot delete (measured: 1955 of them in one developer's store), so a plain
# `rm -rf` stops half-way. The fallback does what the engine's own
# `remove_tree_mapped` does: a user namespace with the subuid range mapped, in
# which the user owns those files. `--one-file-system`: never descend into
# something mounted inside.
purge_dir() {  # $1 = directory, $2 = command prefix ("" or the sudo one)
  $2 rm -rf --one-file-system -- "$1" 2>/dev/null
  [ -e "$1" ] || return 0
  # Root (or sudo) already could, and did not: nothing a userns would add.
  { [ -z "$2" ] && [ "$(id -u)" != 0 ]; } || return 1
  command -v unshare >/dev/null 2>&1 || return 1
  if [ "$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)" = 1 ] \
     && command -v aa-exec >/dev/null 2>&1; then
    aa-exec -p delonix -- unshare --map-auto --map-root-user -- rm -rf --one-file-system -- "$1" 2>/dev/null
  else
    unshare --map-auto --map-root-user -- rm -rf --one-file-system -- "$1" 2>/dev/null
  fi
  [ ! -e "$1" ]
}

# Purges the given directories and says only what is TRUE: «GONE» names what
# was removed, and a directory that is still there is named as still there —
# it used to print «GONE» even when nothing was removed. The rootless store
# (the last argument) is the user's own and is removed without the sudo prefix.
purge_report() {  # $1 = sudo prefix, $2 = state, $3 = config, $4 = rootless store
  pr_sudo=$1; shift
  gone=""; left=""; n=0
  for d in "$@"; do
    n=$((n + 1))
    [ -n "$d" ] && [ -e "$d" ] || continue
    p=$pr_sudo; [ "$n" = 3 ] && p=""
    if purge_dir "$d" "$p"; then
      stepok uninstall "purged $d"; gone="$gone $d"
    else
      warn "could not remove all of $d ($(find "$d" 2>/dev/null | wc -l) entries left) — files a container wrote belong to your subuids: remove them with \`unshare --map-auto --map-root-user rm -rf $d\`, or as root"
      left="$left $d"
    fi
  done
  if [ -n "$gone" ]; then
    warn "--purge: removed$gone — the containers, images, volumes and secrets that lived there are GONE."
  fi
  if [ -z "$gone" ] && [ -z "$left" ]; then
    step uninstall state "nothing to purge (no state or config found)"
  fi
  [ -z "$left" ]
}

do_uninstall() {
  # --user touches ONLY the user's own paths; a user-mode uninstall must never
  # reach the system state/config (/var/lib/delonix, /etc/delonix) — those
  # belong to a system install and need root this mode does not have.
  # The rootless store of the user running this: where a rootless engine keeps
  # its containers, images, volumes and secrets, WHATEVER installed the binary.
  # A system install is used rootless too, so its purge leaving this behind
  # while it printed «GONE» was the bug (found validating #1222).
  # `~/.config/delonix` is not the engine's (nothing reads it) and stays.
  ROOTLESS_DIR="${XDG_DATA_HOME:-$REAL_HOME/.local/share}/delonix"
  if [ "$USER_INSTALL" = 1 ]; then
    BIN_DIR="$REAL_HOME/.local/bin"; U_SUDO=""
    STATE_DIR="$ROOTLESS_DIR"; ROOTLESS_DIR=""
    CONFIG_DIR=""
  else
    BIN_DIR="/usr/local/bin"; U_SUDO="$SUDO"
    STATE_DIR="/var/lib/delonix"
    CONFIG_DIR="/etc/delonix"
  fi
  # Turn boot persistence off FIRST, while the binary is still here to do it —
  # otherwise its systemd units outlive the binary they would re-exec.
  if command -v delonix >/dev/null 2>&1; then
    delonix system boot disable >/dev/null 2>&1 || true
  fi
  removed=0
  for b in delonix delonix-cri delonix-mgmt delonix-node-api delonix-mcp; do
    if [ -e "$BIN_DIR/$b" ]; then
      if $U_SUDO rm -f "$BIN_DIR/$b"; then
        stepok uninstall "$b removed from $BIN_DIR"; removed=$((removed + 1))
      else
        warn "could not remove $BIN_DIR/$b (permission? try with sudo, or --user if it is in \$HOME)"
      fi
    fi
  done
  [ "$removed" = 0 ] && warn "no delonix binaries found in $BIN_DIR (nothing to remove there)"
  if [ "$PURGE" = 1 ]; then
    purge_left=0
    purge_report "$U_SUDO" "$STATE_DIR" "$CONFIG_DIR" "$ROOTLESS_DIR" || purge_left=1
  else
    kept="$STATE_DIR"; [ -n "$CONFIG_DIR" ] && kept="$kept, $CONFIG_DIR"
    [ -n "$ROOTLESS_DIR" ] && kept="$kept and $ROOTLESS_DIR"
    step uninstall state "preserved $kept (pass --purge to remove it)"
  fi
  echo
  echo "left in place (shared host config — remove by hand if you want it gone):"
  echo "  /etc/subuid, /etc/subgid entries; AppArmor profiles; sysctl drop-ins;"
  echo "  the cgroup-delegation drop-in under user@.service; libvirt/qemu packages."
  # A purge that left state behind is not a success: the exit status says so.
  if [ "${purge_left:-0}" = 1 ]; then
    die "uninstall done, but --purge left state behind (named above)"
  fi
  stepok uninstall "done"
}
if [ "$UNINSTALL" = 1 ]; then
  do_uninstall
  exit 0
fi

# ------------------------------------------------------------ detecção de distro
# NUNCA fazer `source /etc/os-release` no shell principal: ele define VERSION/
# NAME/ID e esmagava as nossas variáveis (bug real da v0.4.0 — o instalador
# tentava descarregar a release "18.1", a versão do SO). Subshell isola tudo.
PKG=""
if [ -r /etc/os-release ]; then
  DISTRO_IDS=$(. /etc/os-release; echo "${ID:-} ${ID_LIKE:-}")
  DISTRO_NAME=$(. /etc/os-release; echo "${PRETTY_NAME:-unknown}")
else
  DISTRO_IDS=""
  DISTRO_NAME="unknown"
fi
case " $DISTRO_IDS " in
  *" debian "*|*" ubuntu "*) PKG=apt ;;
  *" fedora "*|*" rhel "*|*" centos "*) PKG=dnf ;;
  *" suse "*|*" opensuse "*|*" sles "*) PKG=zypper ;;
  *" arch "*) PKG=pacman ;;
esac
# Fallback: pelo gestor presente (distros que não declaram ID_LIKE útil).
if [ -z "$PKG" ]; then
  for m in apt-get dnf zypper pacman; do
    command -v "$m" >/dev/null 2>&1 && { PKG=${m%-get}; break; }
  done
fi
[ -n "$PKG" ] || die "unsupported distro (need apt, dnf, zypper or pacman). Deps to install manually: slirp4netns uidmap nftables iproute2 conntrack"
msg "preparing the host ($DISTRO_NAME, $PKG package manager)..."

# ---------------------------------------------------- detecção de hardware
# Serve duas decisões concretas: (a) que variante do binário descarregar
# (x86-64-v3 quando o CPU tem AVX2 — Zen 2+/Haswell+); (b) avisos de
# capacidade (RAM/disco) ANTES de o utilizador bater neles em produção —
# a lição do kubelet a despejar por disk-pressure ficou aprendida.
CPU_MODEL=$(sed -n 's/^model name[^:]*: //p' /proc/cpuinfo | head -1)
NCPU=$(nproc 2>/dev/null || echo '?')
RAM_GB=$(awk '/MemTotal/ {printf "%d", $2/1048576}' /proc/meminfo 2>/dev/null || echo '?')
DISK_FREE_GB=$(df -k --output=avail "$REAL_HOME" 2>/dev/null | tail -1 | awk '{printf "%d", $1/1048576}')
GPU_INFO=""
if command -v lspci >/dev/null 2>&1; then
  # `|| true` is NOT cosmetic. Under `set -euo pipefail`, a `grep` that matches
  # NOTHING exits 1, `pipefail` propagates it, and the assignment fails — which
  # aborted the whole installer, silently, right after the "preparing the host"
  # line. Any machine with no VGA/3D device hits it: every headless server and
  # essentially every VM. Reproduced in a clean Ubuntu 24.04 VM, where the
  # installer died before installing anything and printed no error at all.
  # A cosmetic GPU label must never be able to fail an installation.
  GPU_INFO=$(lspci 2>/dev/null | grep -Ei 'vga|3d controller' \
    | sed -E 's/^[0-9a-f:.]+ +//; s/^(VGA compatible controller|3D controller): +//' \
    | paste -sd ';' - | sed 's/;/ · /g' || true)
elif [ -d /sys/class/drm ] && ls /sys/class/drm/card[0-9] >/dev/null 2>&1; then
  GPU_INFO="present (install pciutils for details)"
fi
CPU_VARIANT=""
# The -v3 variant is an x86-64 microarchitecture level: it does not exist on
# aarch64, where every component is a single binary.
# x86-64-v3 = AVX2+BMI2+FMA. O teu binário genérico continua a ser o fallback.
if [ "$ARCH" = x86_64 ] && grep -qm1 avx2 /proc/cpuinfo && grep -qm1 bmi2 /proc/cpuinfo && grep -qm1 fma /proc/cpuinfo; then
  CPU_VARIANT="-v3"
fi
if [ "$ARCH" = aarch64 ]; then VARIANT_LABEL="aarch64"
elif [ -n "$CPU_VARIANT" ]; then VARIANT_LABEL="x86-64-v3 (AVX2)"; else VARIANT_LABEL="x86-64 baseline"; fi
step host cpu "${CPU_MODEL:-unknown} (${NCPU} cpus, $VARIANT_LABEL)"
step host resources "${RAM_GB}GB RAM · ${DISK_FREE_GB:-?}GB free at $REAL_HOME"
[ -n "$GPU_INFO" ] && step host gpu "$GPU_INFO"
[ "${RAM_GB:-8}" != '?' ] && [ "${RAM_GB:-8}" -lt 2 ] 2>/dev/null && warn "less than 2GB of RAM — VMs will be tight; containers are fine"
[ -n "$DISK_FREE_GB" ] && [ "$DISK_FREE_GB" -lt 10 ] 2>/dev/null && warn "less than 10GB free — image pulls and container rootfs fill the disk fast (the kubelet evicts pods under disk pressure)"

# ------------------------------------------------------------------ --print-plan
# Diz o que ia fazer e SAI, antes de instalar, escrever ou activar nada. É a
# resposta à pergunta «o que é que isto me vai meter na máquina?», que até aqui
# só se podia responder correndo o instalador. Fica depois da detecção (distro,
# arch, hardware) de propósito: o plano nomeia o gestor de pacotes real, e tudo
# o que corre acima é leitura.
if [ "$PRINT_PLAN" = 1 ]; then
  _on() { if [ "$1" = 1 ]; then printf 'yes'; else printf 'no'; fi; }
  echo
  echo "plan for this host ($DISTRO_NAME, $PKG, $ARCH) — nothing was changed:"
  echo
  echo "  always:"
  echo "    binary                 delonix $( [ "$WITH_BINARY" = 1 ] && echo "(signed download, verified)" || echo "(--no-binary: skipped)" )"
  echo "    rootless networking    slirp4netns, uidmap, nftables, iproute2, conntrack"
  echo "    host config            /etc/subuid, /etc/subgid, AppArmor profile, sysctl drop-in"
  echo "    cgroup delegation      $(_on "$WITH_DELEGATE")"
  echo "    shell completion       bash, zsh, fish + manpages"
  echo
  echo "  VMs (--no-vm turns the block off):          $(_on "$WITH_VM")"
  # Sem a versão aqui de propósito: o pin ($CH_STATIC_VERSION) vive no bloco de
  # VMs, e repeti-lo aqui era uma segunda fonte de verdade a divergir — e a
  # variável nem está definida neste ponto do script (set -u abortava).
  echo "    cloud-hypervisor       $(_on "$WITH_VM")  (upstream static binary, version-pinned + checksum; CLOUDHV.fd and hypervisor-fw)"
  echo "    qemu-img, cloud-localds  $(_on "$WITH_VM")"
  echo "    libvirt + qemu-system  $(_on "$WITH_LIBVIRT")  (fallback backend; several minutes of apt — --with-libvirt)"
  echo
  echo "  developer extras (all off unless asked; --dev turns them all on):"
  echo "    VM image building      $(_on "$WITH_IMAGE_BUILD")  (libguestfs-tools, dhclient, kernel chmod, builds passt)"
  echo "    delonix-cri            $(_on "$WITH_CRI")  (Kubernetes CRI shim)"
  echo "    GPU                    $(_on "$WITH_GPU")  (nvidia-container-toolkit, only on a host with a GPU)"
  echo "    kernel tuning          $(_on "$WITH_TUNE")"
  echo "    net capture            $(_on "$WITH_NETCAPTURE")  (tcpdump)"
  echo "    scale tuning           $(_on "$PRODUCTION")  (--production)"
  echo "    performance prompts    $( [ "$PERFORMANCE" = 0 ] && echo no || echo "$PERFORMANCE" )  (CPU governor, THP, GC timer)"
  echo
  echo "  run it for real by dropping --print-plan; everything above is opt-in by flag."
  exit 0
fi

PKG_UPDATED=0
pkg_install() {
  # Instala o 1.º candidato disponível de uma lista "a|b|c" (os nomes variam
  # entre distros e versões — tentar por ordem é mais robusto que uma tabela
  # rígida por VERSION_ID).
  local candidates="$1" c
  for c in ${candidates//|/ }; do
    case "$PKG" in
      apt)
        [ "$PKG_UPDATED" = 1 ] || { $SUDO apt-get update -qq || true; PKG_UPDATED=1; }
        if $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$c" >/dev/null 2>&1; then return 0; fi ;;
      dnf)
        if $SUDO dnf install -y -q "$c" >/dev/null 2>&1; then return 0; fi ;;
      zypper)
        if $SUDO zypper --non-interactive install --no-recommends "$c" >/dev/null 2>&1; then return 0; fi ;;
      pacman)
        [ "$PKG_UPDATED" = 1 ] || { $SUDO pacman -Sy --noconfirm >/dev/null 2>&1 || true; PKG_UPDATED=1; }
        if $SUDO pacman -S --noconfirm --needed "$c" >/dev/null 2>&1; then return 0; fi ;;
    esac
  done
  return 1
}

# O índice de pacotes actualiza-se UMA vez, no shell principal — o spin corre
# o pkg_install em subshell e a mutação de PKG_UPDATED perder-se-ia lá dentro.
pkg_update_once() {
  [ "$PKG_UPDATED" = 1 ] && return 0
  case "$PKG" in
    apt) $SUDO apt-get update -qq >/dev/null 2>&1 || true ;;
    pacman) $SUDO pacman -Sy --noconfirm >/dev/null 2>&1 || true ;;
  esac
  PKG_UPDATED=1
}

require_dep() {
  # $1 = fase; $2 = comando que tem de existir no fim; $3 = candidatos; $4 = razão
  local phase="$1" cmd="$2" pkgs="$3" why="$4"
  if has_cmd "$cmd"; then skip "$phase" "$cmd"; return 0; fi
  pkg_update_once
  spin "$phase" "$cmd" "installing ($why)..." pkg_install "$pkgs" \
    || die "could not install '$pkgs' — install it with your package manager and re-run"
  has_cmd "$cmd" || die "'$pkgs' installed but '$cmd' is still missing"
  stepok "$phase" "$cmd"
}

optional_dep() {
  local phase="$1" cmd="$2" pkgs="$3" why="$4"
  if has_cmd "$cmd"; then skip "$phase" "$cmd"; return 0; fi
  pkg_update_once
  if spin "$phase" "$cmd" "installing ($why)..." pkg_install "$pkgs" && has_cmd "$cmd"; then
    stepok "$phase" "$cmd"
  else
    warn "$cmd unavailable on this distro — $why will not work until you install it"
  fi
}

# --------------------------------------------------------------------- binário
if [ "$WITH_BINARY" = 1 ]; then
  if [ "$USER_INSTALL" = 1 ]; then
    BIN_DIR="$REAL_HOME/.local/bin"
    mkdir -p "$BIN_DIR"
    BIN_SUDO=""
  else
    BIN_DIR="/usr/local/bin"
    BIN_SUDO="$SUDO"
  fi
  if [ "$VERSION" = latest ]; then
    BASE_URL="https://github.com/$REPO/releases/latest/download"
  else
    BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
  fi
  command -v curl >/dev/null 2>&1 || require_dep deps curl curl "release downloads"
  TMP=$(mktemp -d)
  CLEANUP_TMP="$TMP"
  # Variante optimizada para o CPU (x86-64-v3: AVX2/BMI2/FMA) quando ele a
  # suporta; releases antigas podem não a ter — fallback para o genérico.
  #
  # BUG CORRIGIDO AQUI (achado ao vivo, num host real): esta função e
  # `dl_main` abaixo corriam sob `set -e`, mas terminavam SEMPRE com `echo`
  # (aqui) ou com o `curl` da SHA256SUMS a não ser verificado explicitamente
  # (lá) — e como as duas correm dentro de `spin ... || die`, o `errexit`
  # fica SUSPENSO para toda a árvore de chamadas aninhada sob esse `||`
  # (comportamento documentado do bash: uma falha só dispara o `set -e` se
  # NÃO estiver a ser testada por `&&`/`||`/`if` — e essa suspensão propaga-se
  # para dentro de funções chamadas nesse contexto). Resultado real, visto num
  # host: o `curl` da SHA256SUMS falhava com "Failure when receiving data
  # from the peer" (erro de rede transitório), a falha era engolida em
  # silêncio, e só aparecia depois como "SHA256 verification FAILED —
  # corrupted or tampered download" — mensagem enganosa (implica adulteração/
  # MITM) para o que era só uma transferência que falhou. Corrigido com
  # `|| return 1` explícito em cada `curl` que tem de ser fatal — controlo de
  # fluxo explícito não depende do estado (in)consistente do `errexit`.
  fetch_asset() { # $1 nome-base (delonix|delonix-cri|delonix-mcp|delonix-mgmt) → devolve o nome descarregado, ou falha
    local base="$1" asset="$1-${ARCH}${CPU_VARIANT}-linux"
    if [ -n "$CPU_VARIANT" ]; then
      if curl -fsSL -o "$TMP/$asset" "$BASE_URL/$asset" 2>/dev/null; then
        echo "$asset"
        return 0
      fi
      warn "$asset is not in this release — falling back to the generic binary"
      asset="$base-${ARCH}-linux"
    fi
    curl -fsSL -o "$TMP/$asset" "$BASE_URL/$asset" || return 1
    echo "$asset"
  }
  verify_asset() { # nunca instalar um download sem conferir contra o SHA256SUMS
    [ -s "$TMP/SHA256SUMS" ] \
      || die "could not download SHA256SUMS — check your network and re-run (this is a download failure, not a corrupted/tampered file)"
    ( cd "$TMP" && grep -E " $1\$" SHA256SUMS | sha256sum -c - >/dev/null 2>&1 ) \
      || die "SHA256 verification FAILED for $1 — corrupted or tampered download, aborting"
  }
  # A assinatura é o que distingue "não corrompeu" de "veio mesmo de nós". Corre
  # ANTES de qualquer verify_asset: sem SHA256SUMS autêntico, os hashes que ele
  # contém não valem nada. FAIL-CLOSED — qualquer coisa que corra mal aborta.
  verify_signature() {
    if [ "$SKIP_SIG" = 1 ]; then
      warn "signature verification SKIPPED (--insecure-skip-signature) — you are trusting whatever the network served"
      return 0
    fi
    if [ "$MINISIGN_PUBKEY" = "__POR_PREENCHER__" ]; then
      warn "this install.sh has no release public key embedded — cannot verify authenticity, only transfer integrity"
      return 0
    fi
    if ! command -v minisign >/dev/null 2>&1; then
      step binary signature "installing minisign to verify the release..."
      pkg_install minisign >/dev/null 2>&1 || true
    fi
    command -v minisign >/dev/null 2>&1 \
      || die "minisign is needed to verify the release signature and could not be installed — install it (apt/dnf/pacman install minisign) and re-run, or use --insecure-skip-signature if you accept the risk"
    curl -fsSL -o "$TMP/SHA256SUMS.minisig" "$BASE_URL/SHA256SUMS.minisig" \
      || die "this release has no signature (SHA256SUMS.minisig) — releases before signing was introduced need --insecure-skip-signature"
    printf 'untrusted comment: delonix-runtime release key\n%s\n' "$MINISIGN_PUBKEY" > "$TMP/delonix.pub"
    ( cd "$TMP" && minisign -V -p delonix.pub -m SHA256SUMS >/dev/null 2>&1 ) \
      || die "SIGNATURE verification FAILED for SHA256SUMS — this release was NOT signed by the delonix key. Do not install. Report it at https://github.com/$REPO/security"
    step binary signature "minisign verified (SHA256SUMS)"
  }
  dl_main() {
    curl -fsSL -o "$TMP/SHA256SUMS" "$BASE_URL/SHA256SUMS" || return 1
    fetch_asset delonix > "$TMP/.asset-delonix"
  }
  spin binary delonix "downloading ($VERSION, $VARIANT_LABEL)..." dl_main \
    || die "download failed — check the network and that the release exists"
  verify_signature
  DELONIX_ASSET=$(cat "$TMP/.asset-delonix")
  verify_asset "$DELONIX_ASSET"
  step binary delonix "sha256 verified ($DELONIX_ASSET)"
  # ---- Aviso de migração 0.64 -> 0.65+ ------------------------------------
  # A v0.64.0 diz, em três sítios, «nada é obrigatório; os manifestos
  # existentes carregam sem alteração». A v0.65.0 tornou isso falso no MESMO
  # dia: removeu `kind: Storage`, `ShareVolume` e `Egress`. Quem leu as notas da
  # 0.64 e adiou a migração tinha razão nesse dia e fica preso neste upgrade.
  #
  # O aviso corre ANTES de o binário ser substituído — depois já não há como
  # saber de onde se veio — e só quando se vem MESMO de uma 0.64.x, para não
  # ser ruído numa instalação nova.
  PREV_VER=$(command -v delonix >/dev/null 2>&1 && delonix --version 2>/dev/null | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)
  case "$PREV_VER" in
    0.64.*)
      warn "upgrading from $PREV_VER: three Kinds were REMOVED in 0.65.0 and manifests using them stop loading."
      warn "  kind: Storage      -> kind: Volume with an nfs:/cifs:/webdav: block"
      warn "  kind: ShareVolume  -> kind: Volume with a share: block"
      warn "  kind: Egress       -> kind: NetworkPolicy with direction: egress"
      warn "  migration: https://ngolacloud.github.io/delonix/estrutura.html"
      ;;
  esac
  # Guarda explícita: sem `--user` isto é a 1ª chamada a sudo do script (a
  # autenticação eager foi adiada para depois desta secção — ver a nota mais
  # abaixo). Sem `|| die`, um sudo sem TTY/credencial cache abortava aqui por
  # `set -e` com o stderr cru do sudo, em vez de um erro claro e accionável.
  $BIN_SUDO install -m 0755 "$TMP/$DELONIX_ASSET" "$BIN_DIR/delonix" \
    || die "could not install the delonix binary to $BIN_DIR — sudo failed or the destination isn't writable (use --user for a no-root install to \$HOME/.local/bin, or ensure sudo works non-interactively)"
  stepok binary "delonix -> $BIN_DIR/delonix"
  # A node that already has `delonix-cri` here gets it upgraded WITH the CLI:
  # without `--with-cri` a re-run left the old CRI serving the kubelet against a
  # new CLI it calls back, with nothing saying so (2026-12-02 production review).
  if [ "$WITH_CRI" = 0 ] && [ -x "$BIN_DIR/delonix-cri" ]; then
    WITH_CRI=1
    msg "delonix-cri is installed in $BIN_DIR — upgrading it together with delonix"
  fi
  if [ "$WITH_CRI" = 1 ]; then
    dl_cri() { fetch_asset delonix-cri > "$TMP/.asset-cri"; }
    spin binary delonix-cri "downloading..." dl_cri \
      || die "delonix-cri download failed"
    CRI_ASSET=$(cat "$TMP/.asset-cri")
    verify_asset "$CRI_ASSET"
    CRI_CHANGED=1
    if [ -f "$BIN_DIR/delonix-cri" ] && cmp -s "$TMP/$CRI_ASSET" "$BIN_DIR/delonix-cri"; then
      CRI_CHANGED=0
    fi
    $BIN_SUDO install -m 0755 "$TMP/$CRI_ASSET" "$BIN_DIR/delonix-cri" \
      || die "could not install delonix-cri to $BIN_DIR — sudo failed or the destination isn't writable"
    stepok binary "delonix-cri -> $BIN_DIR/delonix-cri"
    # A running unit keeps the OLD binary mapped until it restarts. Restarted
    # only when the binary changed and the unit runs THIS file — a CRI restart
    # is what any runtime upgrade does; the containers are not its children.
    if [ "$CRI_CHANGED" = 1 ] && command -v systemctl >/dev/null 2>&1 \
      && systemctl is-active --quiet delonix-cri 2>/dev/null \
      && systemctl show -p ExecStart delonix-cri 2>/dev/null | grep -q "$BIN_DIR/delonix-cri"; then
      if $BIN_SUDO systemctl restart delonix-cri; then
        stepok binary "delonix-cri.service restarted on the new binary"
      else
        warn "delonix-cri was upgraded but the unit did not restart — run: sudo systemctl restart delonix-cri"
      fi
    fi
  fi
  # `delonix mcp`, `delonix serve api` and `delonix serve node-api` run the
  # `delonix-mcp`, `delonix-mgmt` and `delonix-node-api` next to `delonix`
  # (ADR-0040 D2.4 as amended): installed by default, so the
  # commands work after a plain install. A release from before the split has no
  # such asset — a warning, not a failure.
  for SERVER in delonix-mcp:mcp delonix-mgmt:"serve api" delonix-node-api:"serve node-api"; do
    SNAME=${SERVER%%:*}; SCMD=${SERVER#*:}
    dl_server() { fetch_asset "$SNAME" > "$TMP/.asset-$SNAME"; }
    if spin binary "$SNAME" "downloading..." dl_server; then
      SASSET=$(cat "$TMP/.asset-$SNAME")
      verify_asset "$SASSET"
      $BIN_SUDO install -m 0755 "$TMP/$SASSET" "$BIN_DIR/$SNAME" \
        || die "could not install $SNAME to $BIN_DIR — sudo failed or the destination isn't writable"
      stepok binary "$SNAME -> $BIN_DIR/$SNAME"
    else
      warn "$SNAME is not published for $VERSION — \`delonix $SCMD\` will not work with this release"
    fi
  done
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) warn "$BIN_DIR is not in your PATH" ;; esac
  # Um delonix ANTIGO mais à frente no PATH faz sombra ao acabado de instalar
  # (caso real: um build 0.3.0 em ~/.local/bin escondia o 0.4.2 e ressuscitava
  # bugs já corrigidos). Detectar e dizer alto qual apagar.

  ACTIVE=$(command -v delonix 2>/dev/null || true)
  if [ -n "$ACTIVE" ] && [ "$ACTIVE" != "$BIN_DIR/delonix" ]; then
    warn "another delonix shadows the one just installed: '$ACTIVE' ($("$ACTIVE" --version 2>/dev/null || echo unknown version)) comes first in PATH — remove it (rm $ACTIVE) to use $BIN_DIR/delonix"
  fi
  # Os três servidores irmãos podem ter uma cópia antiga noutro sítio do PATH
  # (medido: um `delonix-cri` em ~/.local/bin ao lado de um `delonix` novo em
  # /usr/local/bin). NÃO se corre `--version` aqui: o `delonix-cri` ignora-o e
  # ARRANCA o servidor. Compara-se o conteúdo, que não executa nada.
  for SIB in delonix-cri delonix-mcp delonix-mgmt delonix-node-api; do
    for OTHER in $(type -ap "$SIB" 2>/dev/null | awk '!seen[$0]++'); do
      [ "$OTHER" = "$BIN_DIR/$SIB" ] && continue
      if [ -f "$BIN_DIR/$SIB" ] && cmp -s "$OTHER" "$BIN_DIR/$SIB"; then continue; fi
      warn "a different $SIB is in PATH at '$OTHER' (not the release just installed) — it can be refused for being another version; remove it: rm $OTHER"
    done
  done
else
  BIN_DIR=$(dirname "$(command -v delonix 2>/dev/null || echo /usr/local/bin/delonix)")
fi

# BUG REAL corrigido aqui: `sudo -v` corria logo no arranque do script,
# incondicionalmente para qualquer utilizador não-root — ANTES sequer de
# saber se alguma coisa ia precisar de root. Um `--user` com todas as
# dependências já satisfeitas (o caso normal de voltar a correr o instalador
# só para apanhar uma release nova) morria em "sudo authentication failed"
# sem chegar a tocar no binário — reproduzido ao vivo (sem TTY/sudo cache):
# o binário ficava na versão antiga, mesmo com o download/verificação/
# instalação em si a funcionarem perfeitamente quando testados isolados.
# Adiar a autenticação para AQUI — depois do binário já descarregado,
# verificado e instalado — mantém a garantia original ("um `pkg_install`
# falhado adiante significa mesmo 'pacote indisponível', nunca 'sudo falhou
# em silêncio'") para tudo o que se segue, e deixa de bloquear o único
# caminho que não precisa de root nenhum.
if [ -n "$SUDO" ]; then
  msg "some steps need root — sudo may ask for your password"
  # `sudo -n true` primeiro: com `NOPASSWD: ALL` o `sudo -v` pede password na
  # mesma (não é um comando), e sem tty o instalador morria aqui num host onde o
  # sudo funciona sem password — medido a aplicar o --performance neste host.
  sudo -n true 2>/dev/null || sudo -v || die "sudo authentication failed — run again and enter your password, or run as root"
fi

# ------------------------------------------------- dependências core (containers)
require_dep deps slirp4netns slirp4netns                    "rootless networking / published ports"
require_dep deps newuidmap   "uidmap|shadow-utils|shadow"   "multi-uid rootless containers (images with non-root users)"
require_dep deps nft         nftables                       "SDN firewall / port DNAT"
require_dep deps ip          "iproute2|iproute"             "SDN interfaces (veth/bridge)"
optional_dep deps conntrack  "conntrack|conntrack-tools"    "connection cleanup on port unpublish"

# ------------------------------------------------------------- subuid / subgid
# Sem um intervalo de subuids, o userns rootless só mapeia 1 uid — qualquer
# imagem com USER não-root falha. É EXACTAMENTE o erro que motivou este script.
ensure_subid() {
  local file="$1" flag="$2"
  if grep -q "^$REAL_USER:" "$file" 2>/dev/null; then
    skip rootless "${file#/etc/}"
    return 0
  fi
  step rootless "${file#/etc/}" "adding range 100000-165535 for $REAL_USER..."
  if command -v usermod >/dev/null 2>&1 && $SUDO usermod "$flag" 100000-165535 "$REAL_USER" 2>/dev/null; then
    stepok rootless "${file#/etc/}"
  else
    # Distros com usermod sem suporte a --add-subuids: append directo.
    echo "$REAL_USER:100000:65536" | $SUDO tee -a "$file" >/dev/null
    stepok rootless "${file#/etc/}"
  fi
}
ensure_subid /etc/subuid --add-subuids
ensure_subid /etc/subgid --add-subgids

# ------------------------------------------- AppArmor (Ubuntu 23.10+/derivados)
# Com kernel.apparmor_restrict_unprivileged_userns=1, um binário sem perfil não
# pode criar user namespaces — o delonix morreria logo no unshare(). O perfil
# unconfined+userns é o mecanismo OFICIAL do Ubuntu para autorizar uma app.
if [ "$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)" = 1 ]; then
  step rootless apparmor "the host restricts unprivileged userns — installing profile..."
  if command -v apparmor_parser >/dev/null 2>&1; then
    printf 'abi <abi/4.0>,\ninclude <tunables/global>\nprofile delonix %s/delonix flags=(unconfined) {\n  userns,\n}\n' "$BIN_DIR" \
      | $SUDO tee /etc/apparmor.d/delonix >/dev/null
    $SUDO apparmor_parser -r /etc/apparmor.d/delonix \
      && stepok rootless apparmor \
      || warn "could not load the AppArmor profile — rootless containers may fail to start"
  else
    warn "apparmor_parser missing while the userns restriction is active — install apparmor or set kernel.apparmor_restrict_unprivileged_userns=0"
  fi
fi
# Debian antigo: userns desligado por sysctl dedicado.
if [ "$(sysctl -n kernel.unprivileged_userns_clone 2>/dev/null || echo 1)" = 0 ]; then
  step rootless userns "enabling kernel.unprivileged_userns_clone..."
  echo 'kernel.unprivileged_userns_clone=1' | $SUDO tee /etc/sysctl.d/99-delonix-userns.conf >/dev/null
  $SUDO sysctl -q kernel.unprivileged_userns_clone=1
  stepok rootless userns
fi

# ------------------------------------------------------------ dependências de VM
NEED_RELOGIN=0
if [ "$WITH_VM" = 1 ]; then
  optional_dep vm qemu-img     "qemu-utils|qemu-img|qemu-tools"                    "VM overlay disks"
  optional_dep vm cloud-localds "cloud-image-utils|cloud-utils"                     "cloud-init seed ISOs (vm create --ssh-key/--user-data)"
  # Backend preferido onde a distro o empacota (Fedora/Arch/openSUSE); nas
  # famílias Debian não existe no arquivo — o libvirt abaixo é o fallback
  # que o delonix auto-detecta.
  # Backend PREFERIDO do motor (delonix-vm tenta-o primeiro; virsh é fallback).
  # Onde a distro não o empacota (famílias Debian/Ubuntu), instala o binário
  # ESTÁTICO oficial do upstream. O upstream não publica um SHA256SUMS nem
  # assinatura (ao contrário das nossas próprias releases, ver acima) — por
  # isso os três firmwares desta secção são PINADOS por nós: versão/tag fixa
  # (nunca `releases/latest`) + hash calculado uma vez e verificado aqui.
  # Actualizar exige mudar os dois — versão e hash — no MESMO commit, a
  # mesma disciplina do `lang_ratchet.py --update`. Sem isto, um upstream
  # comprometido ou um TLS-stripping serviriam um binário diferente sem
  # detecção nenhuma — achado MÉDIO da auditoria de segurança #2.
  CH_STATIC_VERSION="v53.0"
  CH_STATIC_SHA256="448af3d4e59b22c2987f7df94c213ad40fb53a10d437e42b5ee6c4fce7c29ecc"
  EDK2_TAG="ch-f308d878a6"
  EDK2_SHA256="edd3ceb8de672ec4317a9d68de1f5edc9f48ef2c0283853c7c681332573ff46a"
  CH_ASSET=cloud-hypervisor-static
  EDK2_ASSET=CLOUDHV.fd
  if [ "$ARCH" = aarch64 ]; then
    # Upstream publishes both for arm64 under other names. The firmware is
    # installed where the engine looks for it, whatever the asset was called.
    CH_ASSET=cloud-hypervisor-static-aarch64
    CH_STATIC_SHA256="f192b510eea1c710cbc439d716bb0573c223fc463dbe3e6523788a2b7ef62850"
    EDK2_ASSET=CLOUDHV_EFI.fd
    EDK2_SHA256="de66007bf27bf0cb16c93264a9d6c7b87d5245bfba8c0b327566284b6e8a8cbc"
  fi
  HYPFW_VERSION="0.5.0"
  HYPFW_SHA256="4a0a1e977368f6b15d2198a216bdedf9a350bf5e5ae07e29e695373ec16ad958"
  verify_pinned_sha256() { # $1=ficheiro local  $2=hash esperado
    [ "$(sha256sum "$1" | awk '{print $1}')" = "$2" ]
  }
  if ! command -v cloud-hypervisor >/dev/null 2>&1; then
    if pkg_install cloud-hypervisor >/dev/null 2>&1; then
      stepok vm cloud-hypervisor
    else
      CH_URL="https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/$CH_STATIC_VERSION/$CH_ASSET"
      fetch_ch() {
        curl -fsSL -o /tmp/cloud-hypervisor-static.$$ "$CH_URL" \
          && verify_pinned_sha256 /tmp/cloud-hypervisor-static.$$ "$CH_STATIC_SHA256" \
          && $SUDO install -m 0755 /tmp/cloud-hypervisor-static.$$ /usr/local/bin/cloud-hypervisor
      }
      if spin vm cloud-hypervisor "not packaged on this distro — fetching the pinned static binary ($CH_STATIC_VERSION)..." fetch_ch; then
        rm -f /tmp/cloud-hypervisor-static.$$
        stepok vm "cloud-hypervisor -> /usr/local/bin/cloud-hypervisor ($(/usr/local/bin/cloud-hypervisor --version 2>/dev/null | head -1))"
      else
        rm -f /tmp/cloud-hypervisor-static.$$
        warn "could not fetch/verify cloud-hypervisor $CH_STATIC_VERSION (checksum mismatch means a tampered or corrupted download — not installed) — the libvirt backend below remains the fallback"
      fi
    fi
  else
    skip vm cloud-hypervisor
  fi
  # Firmware do Cloud Hypervisor: o CH não tem BIOS, por isso uma cloud image
  # (a golden `delonix vm pull`) só arranca com firmware. São instalados DOIS,
  # e o motor prefere o EDK2 (ver `default_ch_firmware`).
  #
  # PORQUÊ os dois, medido em 2026-08-12 e não suposto: sob o `hypervisor-fw`
  # NENHUMA imagem deste projecto arrancava em CH — as `delonix-vm-base:*`
  # ficavam com o overlay a 448 KiB (o SO nunca escreveu nada) e a golden k8s
  # morria no shim de Secure Boot (`import_mok_state() failed: Unsupported`).
  # Com o EDK2 `CLOUDHV.fd` arrancam e ganham IP na SDN: ubuntu-24.04 em 7,8s,
  # ubuntu-26.04 e debian-bookworm em 5s, rocky-9 em 32s, a golden em 7s.
  # O `hypervisor-fw` continua a ser instalado como recurso (é ~150 KB, arranca
  # mais depressa onde funcione, e tirá-lo mudaria o comportamento de uma VM
  # que hoje dependa dele).
  EDK2_DEST=/usr/local/share/delonix/CLOUDHV.fd
  if [ ! -e "$EDK2_DEST" ]; then
    EDK2_URL="https://github.com/cloud-hypervisor/edk2/releases/download/$EDK2_TAG/$EDK2_ASSET"
    fetch_edk2() {
      $SUDO mkdir -p /usr/local/share/delonix \
        && curl -fsSL -o /tmp/CLOUDHV.fd.$$ "$EDK2_URL" \
        && verify_pinned_sha256 /tmp/CLOUDHV.fd.$$ "$EDK2_SHA256" \
        && $SUDO install -m 0644 /tmp/CLOUDHV.fd.$$ "$EDK2_DEST"
    }
    if spin vm CLOUDHV.fd "fetching the EDK2 firmware for Cloud Hypervisor ($EDK2_TAG)..." fetch_edk2; then
      rm -f /tmp/CLOUDHV.fd.$$
      stepok vm "CLOUDHV.fd -> $EDK2_DEST"
    else
      rm -f /tmp/CLOUDHV.fd.$$
      warn "could not fetch/verify the EDK2 firmware $EDK2_TAG (checksum mismatch means a tampered or corrupted download — not installed) — a Cloud Hypervisor VM will fall back to rust-hypervisor-fw, which boots none of the delonix images (use --backend libvirt)"
    fi
  else
    skip vm CLOUDHV.fd
  fi
  FW_DEST=/usr/local/share/delonix/hypervisor-fw
  if [ "$ARCH" != x86_64 ]; then
    step vm hypervisor-fw "x86-64 only — not installed on $ARCH"
  elif [ ! -e "$FW_DEST" ]; then
    FW_URL="https://github.com/cloud-hypervisor/rust-hypervisor-firmware/releases/download/$HYPFW_VERSION/hypervisor-fw"
    fetch_fw() {
      $SUDO mkdir -p /usr/local/share/delonix \
        && curl -fsSL -o /tmp/hypervisor-fw.$$ "$FW_URL" \
        && verify_pinned_sha256 /tmp/hypervisor-fw.$$ "$HYPFW_SHA256" \
        && $SUDO install -m 0644 /tmp/hypervisor-fw.$$ "$FW_DEST"
    }
    if spin vm hypervisor-fw "fetching the Cloud Hypervisor firmware ($HYPFW_VERSION)..." fetch_fw; then
      rm -f /tmp/hypervisor-fw.$$
      stepok vm "hypervisor-fw -> $FW_DEST"
    else
      rm -f /tmp/hypervisor-fw.$$
      warn "could not fetch/verify rust-hypervisor-fw $HYPFW_VERSION (checksum mismatch means a tampered or corrupted download — not installed) — `vm create` of a cloud image will need --firmware or --backend libvirt"
    fi
  else
    skip vm hypervisor-fw
  fi
  # ---------------------------------------------------------------------------
  # libvirt: o backend de RESERVA, e por isso NÃO entra na instalação do
  # utilizador final (só com --with-libvirt ou --dev).
  #
  # Porquê, medido e não suposto: o motor PREFERE o Cloud Hypervisor (ver
  # `default_ch_firmware` e providers.yaml acima) e só cai no libvirt quando o
  # CH falta. Instalar os dois por omissão pagava o bloco mais caro do
  # instalador sem o usar: `apt-get install -y -qq libvirt-daemon-system`
  # levou 4m54s neste host (12:15:16 -> 12:20:10 em /var/log/apt/history.log),
  # e ainda assim era só um Upgrade. Com `qemu-system-x86` ao lado, é a maior
  # fatia do tempo total — para um backend que a máquina nunca chega a usar.
  if [ "$WITH_LIBVIRT" = 1 ]; then
    optional_dep vm virsh "libvirt-clients|libvirt-client|libvirt"                    "libvirt VM backend (fallback)"
    # The emulator must match the host: asking for qemu-system-x86_64 on aarch64
    # reported QEMU missing and then installed the wrong (x86) emulator.
    if [ "$ARCH" = aarch64 ]; then
      QEMU_BIN=qemu-system-aarch64
      QEMU_PKGS="qemu-system-arm|qemu-system-aarch64|qemu-kvm|qemu-base|qemu"
    else
      QEMU_BIN=qemu-system-x86_64
      QEMU_PKGS="qemu-system-x86|qemu-kvm|qemu-base|qemu"
    fi
    if ! command -v "$QEMU_BIN" >/dev/null 2>&1 && [ ! -e /usr/libexec/qemu-kvm ]; then
      step vm qemu-kvm "installing..."
      pkg_install "$QEMU_PKGS" >/dev/null 2>&1 \
        && stepok vm qemu-kvm || warn "could not install QEMU — libvirt VMs will not start"
    else
      skip vm qemu-kvm
    fi
    pkg_install "libvirt-daemon-system|libvirt-daemon-qemu|libvirt-daemon-kvm|libvirt" >/dev/null 2>&1 || true
    # libvirtd activo (socket-activated onde suportado).
    if command -v systemctl >/dev/null 2>&1; then
      $SUDO systemctl enable --now libvirtd.socket >/dev/null 2>&1 \
        || $SUDO systemctl enable --now libvirtd >/dev/null 2>&1 \
        || warn "could not enable libvirtd — start it manually before creating VMs"
    fi
  else
    step vm libvirt "skipped — Cloud Hypervisor is the preferred backend (--with-libvirt installs the fallback, which costs several minutes of apt)"
  fi
  # Acesso a /dev/kvm sem sudo. O grupo `kvm` serve os DOIS backends (o Cloud
  # Hypervisor abre /dev/kvm directamente), por isso entra sempre; o grupo
  # `libvirt` só existe quando o libvirt foi instalado.
  _vm_groups="kvm"
  [ "$WITH_LIBVIRT" = 1 ] && _vm_groups="kvm libvirt"
  for grp in $_vm_groups; do
    if getent group "$grp" >/dev/null 2>&1 && ! id -nG "$REAL_USER" | tr ' ' '\n' | grep -qx "$grp"; then
      $SUDO usermod -aG "$grp" "$REAL_USER" && { stepok vm "group $grp ($REAL_USER added)"; NEED_RELOGIN=1; }
    fi
  done
  if [ ! -e /dev/kvm ]; then
    warn "/dev/kvm does not exist — hardware virtualization is off (enable VT-x/AMD-V in the BIOS) or you are in a VM without nested virt"
  fi

  # The default VM provider, stated in a file the node and every process on
  # it read (ADR-0054), instead of left to registration order.
  if [ "$USER_INSTALL" = 1 ]; then
    if [ "$(id -u)" -ne 0 ] && [ -n "${XDG_CONFIG_HOME:-}" ]; then
      PROVIDERS_FILE="$XDG_CONFIG_HOME/delonix/providers.yaml"
    else
      PROVIDERS_FILE="$REAL_HOME/.config/delonix/providers.yaml"
    fi
    _pc_priv=""
  else
    PROVIDERS_FILE=/etc/delonix/providers.yaml
    _pc_priv="$SUDO"
  fi
  _pc_rc=0
  write_providers_config "$PROVIDERS_FILE" "$VM_PROVIDER" "$_pc_priv" || _pc_rc=$?
  case "$_pc_rc" in
    0)
      # A --user install run as root wrote into the user's home as root.
      if [ "$USER_INSTALL" = 1 ] && [ "$(id -u)" -eq 0 ] && [ -n "${SUDO_USER:-}" ]; then
        chown -R "$REAL_USER": "$(dirname "$PROVIDERS_FILE")" 2>/dev/null || true
      fi
      stepok vm "providers.yaml (${VM_PROVIDER:+default provider: $VM_PROVIDER}${VM_PROVIDER:-default: auto-detect — Cloud Hypervisor when it can boot, else libvirt}) at $PROVIDERS_FILE" ;;
    3) step vm providers.yaml "kept the existing $PROVIDERS_FILE (never rewritten)" ;;
    *) warn "could not write $PROVIDERS_FILE — VMs fall back to auto-detection until it exists" ;;
  esac
fi

# ------------------------------------------------- tuning de kernel (opt-out)
# Sysctls/módulos que containers, Kubernetes e VMs exigem ou esgotam depressa.
# Cada linha tem uma razão concreta — nada de "tuning" de folclore:
#   inotify         — kubelet/hot-reload esgotam os defaults com poucas dezenas
#                     de containers ("too many open files" enganador).
#   ip_forward      — NAT do libvirt e CNI de k8s precisam de routing no host.
#   overlay         — overlayfs das imagens (carregado on-demand, mas em boot
#                     lockdown/containers aninhados o autoload falha).
#   br_netfilter + bridge-nf-call — requisito documentado do kubeadm (o
#                     kube-proxy precisa de ver tráfego bridged no netfilter).
#   tun             — slirp4netns/VMs precisam de /dev/net/tun desde o boot.
#   max_map_count   — bases de dados/JVMs em containers (Elasticsearch exige-o).
#   ping_group_range — ping dentro de containers rootless sem CAP_NET_RAW.
if [ "$WITH_TUNE" = 1 ]; then
  step kernel modules "loading overlay/br_netfilter/tun..."
  printf '%s\n' overlay br_netfilter tun | $SUDO tee /etc/modules-load.d/delonix.conf >/dev/null
  for m in overlay br_netfilter tun; do $SUDO modprobe "$m" 2>/dev/null || true; done
  stepok kernel modules
  step kernel sysctls "applying (inotify/ip_forward/bridge-nf/max_map_count)..."
  # The file carries a checksum of what this script wrote. A re-run (every
  # upgrade) rewrites it only while it is still ours: an operator who tuned a
  # value there kept losing it to the next install (2026-12-02 production
  # review). An edited file is kept, applied as it is, and said so.
  SYSCTL_FILE=/etc/sysctl.d/99-delonix.conf
  SYSCTL_BODY='fs.inotify.max_user_watches = 1048576
fs.inotify.max_user_instances = 8192
net.ipv4.ip_forward = 1
net.bridge.bridge-nf-call-iptables = 1
net.bridge.bridge-nf-call-ip6tables = 1
vm.max_map_count = 262144
net.core.somaxconn = 4096
net.ipv4.ping_group_range = 0 2147483647'
  sysctl_sum() { printf '%s\n' "$1" | sha256sum | cut -c1-16; }
  SYSCTL_WRITE=1
  if [ -f "$SYSCTL_FILE" ]; then
    SYSCTL_HAVE=$(grep -v '^#' "$SYSCTL_FILE" | sed '/^[[:space:]]*$/d')
    SYSCTL_MARK=$(sed -n 's/^# delonix-managed sha256=\([0-9a-f]*\).*/\1/p' "$SYSCTL_FILE")
    if [ "$SYSCTL_HAVE" = "$SYSCTL_BODY" ]; then
      SYSCTL_WRITE=1
    elif [ -n "$SYSCTL_MARK" ] && [ "$SYSCTL_MARK" = "$(sysctl_sum "$SYSCTL_HAVE")" ]; then
      SYSCTL_WRITE=1
    else
      SYSCTL_WRITE=0
    fi
  fi
  if [ "$SYSCTL_WRITE" = 1 ]; then
    printf '%s\n%s\n%s\n' \
      "# Delonix Runtime — tuning for containers/k8s/VMs (written by install.sh)." \
      "# delonix-managed sha256=$(sysctl_sum "$SYSCTL_BODY") — edit freely: an edited file is never overwritten." \
      "$SYSCTL_BODY" | $SUDO tee "$SYSCTL_FILE" >/dev/null
  else
    warn "$SYSCTL_FILE was edited by hand — kept as it is (delete it to get the installer's values back)"
  fi
  if $SUDO sysctl -q -p /etc/sysctl.d/99-delonix.conf >/dev/null 2>&1; then
    stepok kernel sysctls
  else
    warn "some sysctls did not apply (kernel without the module?) — they retry on next boot"
  fi
fi

# ------------------------------------------------- portas privilegiadas (opt-in)
# Publicar a porta 80/443 em rootless (`-p 80:80`, `kind: HTTPRoute` com
# `entrypoints: [{port: 80}]`) falha com `slirp_add_hostfwd failed`: quem liga a
# porta do lado do host é o slirp4netns, um processo SEM privilégios, e o kernel
# reserva as portas <1024 (`net.ipv4.ip_unprivileged_port_start`, 1024 por
# omissão). Não é limitação deste motor — o podman e o docker rootless têm o
# mesmo muro e documentam o mesmo contorno.
#
# DELIBERADAMENTE FORA do `--no-tune`/`99-delonix.conf` acima, e OFF por omissão:
# aqueles sysctls afinam limites (inotify, max_map_count) e não alteram nenhuma
# fronteira de privilégio; este BAIXA UMA, para o host inteiro — a partir daqui
# QUALQUER programa de QUALQUER utilizador local pode ligar-se às portas
# 80-1023, incluindo pôr-se à frente de um serviço que ainda não arrancou. Num
# portátil de desenvolvimento é um compromisso razoável; numa máquina partilhada
# ou de produção, a alternativa sem baixar nada é um proxy da porta 80 a correr
# como root (nginx/haproxy/systemd socket) a encaminhar para uma porta alta.
# Por isso: pedido explícito, ficheiro próprio (fácil de auditar e de reverter),
# e o valor a dizer exactamente o que abre.
if [ "$LOW_PORTS" = 1 ]; then
  CUR_LOW=$(sysctl -n net.ipv4.ip_unprivileged_port_start 2>/dev/null || echo 1024)
  if [ "$CUR_LOW" -le 80 ] 2>/dev/null; then
    skip kernel low-ports
  else
    step kernel low-ports "allowing unprivileged binds from port 80 (host-wide)..."
    $SUDO tee /etc/sysctl.d/99-delonix-lowports.conf >/dev/null <<'SYSCTL'
# Delonix Runtime — publicar portas <1024 em rootless (install.sh --low-ports).
# Baixa a fronteira de portas privilegiadas para TODO o host: qualquer programa
# de qualquer utilizador local passa a poder ligar-se a 80-1023.
# Reverter: rm este ficheiro + `sysctl -w net.ipv4.ip_unprivileged_port_start=1024`
net.ipv4.ip_unprivileged_port_start = 80
SYSCTL
    if $SUDO sysctl -q -p /etc/sysctl.d/99-delonix-lowports.conf >/dev/null 2>&1; then
      stepok kernel low-ports
      warn "unprivileged binds now start at port 80 for the WHOLE host (see /etc/sysctl.d/99-delonix-lowports.conf to revert)"
    else
      warn "could not apply net.ipv4.ip_unprivileged_port_start — it retries on next boot"
    fi
  fi
fi

# ------------------------------------------------ aceleradores (GPU), opt-out
# Ate aqui a GPU era uma ETIQUETA: o `step host gpu` la em cima corre um lspci,
# imprime o nome da placa e nao configura NADA. O motor, esse, exige uma spec
# CDI para `--gpus nvidia|all` e para um `--device nvidia.com/gpu=...`, e sem
# ela recusa a corrida com uma mensagem a mandar o utilizador instalar o
# nvidia-container-toolkit e correr `nvidia-ctk cdi generate` A MAO. Dois
# passos manuais no caminho normal de quem so quer correr um container com
# GPU — exactamente o que este instalador existe para nao deixar acontecer.
#
# A fase tem TRES estados por acelerador, e nunca dois:
#   configurado          — ja esta, salta (SKIP)
#   presente mas nao configurado — configura, e diz o que fez
#   ausente              — salta EM SILENCIO. Uma maquina sem GPU nao leva um
#                          aviso amarelo por nao ter uma GPU.
#
# Porque nao vem do gestor de pacotes da distro: o nvidia-container-toolkit nao
# esta nos repositorios do Debian/Ubuntu/Fedora — vem do repositorio da propria
# NVIDIA, e por isso este bloco acrescenta-o (chave + lista) antes de instalar.
# Numa distro cujo repositorio nao publicamos aqui, NAO se inventa: escreve-se
# o comando exacto e segue-se.
#
# AMD e Intel nao precisam de CDI nenhum: `--gpus dri` liga /dev/dri/renderD*
# em cru e o que falta e quase sempre so a pertenca ao grupo `render`.
NEED_GPU_PROOF=0
if [ "$WITH_GPU" = 1 ]; then
  # Deteccao pelo NO, nao pelo lspci: um driver instalado sem modulo carregado
  # nao serve para nada, e /dev/nvidia0 so existe quando o modulo esta de pe.
  HAS_NVIDIA_NODE=0
  ls /dev/nvidia[0-9]* >/dev/null 2>&1 && HAS_NVIDIA_NODE=1
  HAS_NVIDIA_PCI=0
  if command -v lspci >/dev/null 2>&1; then
    lspci -n 2>/dev/null | awk '{print $3}' | grep -qi '^10de:' && HAS_NVIDIA_PCI=1
  fi
  HAS_DRI=0
  ls /dev/dri/renderD* >/dev/null 2>&1 && HAS_DRI=1

  # `ls a b` sai 2 quando UM dos globos nao casa, mesmo tendo listado o outro —
  # e com quatro caminhos a verificar isso dava sempre "nao ha spec", que fazia
  # o instalador regerar por cima de uma spec ja gerada pelo nvidia-cdi-refresh.
  cdi_spec_path() {
    local d f
    for d in /etc/cdi /var/run/cdi; do
      for f in "$d"/*.yaml "$d"/*.yml "$d"/*.json; do
        [ -e "$f" ] && { printf '%s\n' "$f"; return 0; }
      done
    done
    return 1
  }

  if [ "$HAS_NVIDIA_NODE" = 0 ] && [ "$HAS_NVIDIA_PCI" = 1 ]; then
    # Placa no barramento, sem no em /dev: o driver nao esta instalado ou o
    # modulo nao carregou. Nao e este instalador que instala drivers de kernel
    # proprietarios — mas cala-lo seria pior, porque `--gpus all` vai falhar.
    warn "NVIDIA GPU on the bus but no /dev/nvidia* node — the driver is not installed or the module did not load; install your distro's NVIDIA driver, reboot, and re-run this installer to finish the GPU setup"
  fi

  if [ "$HAS_NVIDIA_NODE" = 1 ]; then
    # 1. o toolkit. So ele sabe que bibliotecas o driver INSTALADO exporta —
    #    a versao muda a cada actualizacao e nao se adivinha.
    if command -v nvidia-ctk >/dev/null 2>&1; then
      skip accel nvidia-ctk
    else
      step accel nvidia-ctk "adding the NVIDIA repository and installing nvidia-container-toolkit..."
      _ctk_ok=0
      case "$PKG" in
        apt)
          if curl -fsSL https://nvidia.github.io/libnvidia-container/gpgkey 2>/dev/null \
               | $SUDO gpg --batch --yes --dearmor -o /usr/share/keyrings/nvidia-container-toolkit-keyring.gpg 2>/dev/null \
             && curl -fsSL https://nvidia.github.io/libnvidia-container/stable/deb/nvidia-container-toolkit.list 2>/dev/null \
               | sed 's#deb https://#deb [signed-by=/usr/share/keyrings/nvidia-container-toolkit-keyring.gpg] https://#g' \
               | $SUDO tee /etc/apt/sources.list.d/nvidia-container-toolkit.list >/dev/null; then
            PKG_UPDATED=0   # a lista e nova: o indice tem mesmo de ser relido
            pkg_update_once
            pkg_install nvidia-container-toolkit >/dev/null 2>&1 && _ctk_ok=1
          fi ;;
        dnf)
          if curl -fsSL https://nvidia.github.io/libnvidia-container/stable/rpm/nvidia-container-toolkit.repo 2>/dev/null \
               | $SUDO tee /etc/yum.repos.d/nvidia-container-toolkit.repo >/dev/null; then
            pkg_install nvidia-container-toolkit >/dev/null 2>&1 && _ctk_ok=1
          fi ;;
        *)
          # Nao publicamos o repositorio desta distro. O comando exacto vale
          # mais do que uma tentativa as cegas com o nome errado do pacote.
          warn "install nvidia-container-toolkit from your distro (Arch: pacman -S nvidia-container-toolkit; openSUSE: see https://github.com/NVIDIA/nvidia-container-toolkit), then re-run this installer" ;;
      esac
      if [ "$_ctk_ok" = 1 ] && command -v nvidia-ctk >/dev/null 2>&1; then
        stepok accel nvidia-ctk
      elif [ "$_ctk_ok" = 1 ]; then
        warn "nvidia-container-toolkit installed but nvidia-ctk is not on PATH"
      else
        warn "could not install nvidia-container-toolkit — 'delonix container run --gpus all' will refuse to start until it exists"
      fi
    fi

    # 2. a spec CDI. E ela que o motor le; o toolkit sozinho nao chega, e a
    #    versao 1.17+ do pacote instala um nvidia-cdi-refresh.path que a
    #    regenera em /var/run/cdi a cada boot e a cada troca de driver. Se ele
    #    ja a escreveu, nao se escreve uma segunda em /etc/cdi: duas specs do
    #    mesmo vendor sao lidas as DUAS, e a mais velha sobrevive a uma
    #    actualizacao de driver a apontar para bibliotecas que ja nao existem.
    if cdi_spec_path >/dev/null; then
      skip accel cdi-spec
    elif command -v nvidia-ctk >/dev/null 2>&1; then
      step accel cdi-spec "generating /etc/cdi/nvidia.yaml..."
      $SUDO mkdir -p /etc/cdi
      if $SUDO nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml >/dev/null 2>&1; then
        stepok accel cdi-spec
      else
        warn "nvidia-ctk could not generate the CDI spec — run 'sudo nvidia-ctk cdi generate --output=/etc/cdi/nvidia.yaml' and read its error"
      fi
    fi

    # 3. a spec e util? Uma que nao declare os nos de CONTROLO nao serve: com
    #    /dev/nvidia0 e sem /dev/nvidiactl + /dev/nvidia-uvm, nenhum processo
    #    CUDA inicializa. Vale a pena olhar, porque o modo de falha e um
    #    container que arranca bem e so estoura quando alguem chama a GPU.
    _cdi_spec=$(cdi_spec_path || true)
    if [ -n "$_cdi_spec" ]; then
      if grep -q 'nvidiactl' "$_cdi_spec" 2>/dev/null && grep -q 'nvidia-uvm' "$_cdi_spec" 2>/dev/null; then
        stepok accel gpu-ready
        NEED_GPU_PROOF=1
      else
        warn "the CDI spec at $_cdi_spec does not declare /dev/nvidiactl and /dev/nvidia-uvm — containers will see the GPU node but CUDA will not initialise; regenerate it with 'sudo nvidia-ctk cdi generate'"
      fi
    fi
  fi

  # AMD/Intel (e a parte /dev/dri de uma NVIDIA): sem CDI, so pertenca de
  # grupo. `--gpus dri` liga os nos em cru e e o suficiente para VA-API,
  # Vulkan e ROCm.
  if [ "$HAS_DRI" = 1 ]; then
    _dri_grp=$(stat -c '%G' /dev/dri/renderD128 2>/dev/null || echo render)
    if id -nG "$REAL_USER" 2>/dev/null | tr ' ' '\n' | grep -qx "$_dri_grp"; then
      skip accel dri-group
    elif getent group "$_dri_grp" >/dev/null 2>&1; then
      step accel dri-group "adding $REAL_USER to '$_dri_grp' (for --gpus dri)..."
      $SUDO usermod -aG "$_dri_grp" "$REAL_USER" 2>/dev/null \
        && { stepok accel dri-group; NEED_RELOGIN=1; } \
        || warn "could not add $REAL_USER to '$_dri_grp' — '--gpus dri' will fail with EACCES"
    fi
  fi

  # `[ ... ] && skip ...` seria mais curto e ABORTARIA o instalador: com a
  # condicao falsa o comando devolve 1 e o `set -e` la de cima mata o processo
  # a meio, sem uma linha de erro. Foi assim que a etiqueta de GPU ja matou uma
  # instalacao inteira (ver o comentario do GPU_INFO). Portanto: `if`.
  if [ "$HAS_NVIDIA_NODE" = 0 ] && [ "$HAS_NVIDIA_PCI" = 0 ] && [ "$HAS_DRI" = 0 ]; then
    skip accel gpu
  fi
fi

# ------------------------------------- construir imagens VM (opt-in explicito)
# `delonix vm image build` corre `virt-customize`, que constroi um appliance
# com o supermin. Duas coisas que faltam por omissao num host tipico, e cada uma
# falha de forma que ninguem adivinha:
#
#   isc-dhcp-client — o supermin.d/packages do libguestfs pede-o e o supermin so
#     COPIA pacotes do host: sem ele instalado AQUI, o appliance nasce sem
#     cliente DHCP, nunca obtem IP nem DNS, e o build morre em
#     "Temporary failure resolving 'archive.ubuntu.com'" — um erro que parece de
#     rede do host, e o host tem rede.
#
#   /boot/vmlinuz-* legivel — o supermin copia o kernel do host para o
#     appliance. Debian/Ubuntu instalam-no 0600, e o build morre em
#     "cp: cannot open '/boot/vmlinuz-...' for reading: Permission denied".
#
# O chmod BAIXA UMA FRONTEIRA: o binario do kernel passa a ser legivel por
# qualquer utilizador local (o 0600 existe para dificultar exploits que
# beneficiam de conhecer o kernel exacto). Por isso e opt-in, avisa, e diz como
# reverter — o mesmo tratamento que `--low-ports` ja tem.
if [ "$WITH_IMAGE_BUILD" = 1 ]; then
  optional_dep imgbuild virt-customize "libguestfs-tools|guestfs-tools" "building VM images"
  optional_dep imgbuild dhclient "isc-dhcp-client|dhcp-client|dhcp" "network in the libguestfs appliance"
  UNREADABLE_KERNEL=0
  for k in /boot/vmlinuz-*; do
    [ -e "$k" ] || continue
    [ -r "$k" ] || UNREADABLE_KERNEL=1
  done
  if [ "$UNREADABLE_KERNEL" = 1 ]; then
    step imgbuild kernel-readable "making /boot/vmlinuz-* readable (supermin copies it)..."
    if $SUDO chmod 0644 /boot/vmlinuz-* 2>/dev/null; then
      stepok imgbuild kernel-readable
      warn "the host kernel is now world-READABLE (revert: sudo chmod 0600 /boot/vmlinuz-*)"
    else
      warn "could not chmod /boot/vmlinuz-* — `vm image build` will fail in supermin"
    fi
  else
    skip imgbuild kernel-readable
  fi

  # ---- passt: o libguestfs usa-o para dar rede ao appliance, e o empacotado
  # do Ubuntu 24.04 ARRANCA e nunca atribui lease. O que se ve nao tem a
  # palavra passt em lado nenhum: o dhclient espera ~300s, o build segue SEM
  # rede, e falha la a frente com o gestor de pacotes a nao resolver um
  # mirror — le-se como "o teu DNS esta partido". Medido outra vez a
  # 2026-08-18, a construir a delonix-vm-base.
  #
  # O remedio ja estava escrito na mensagem de erro do motor, como PASSO
  # MANUAL. Um passo manual no caminho de quem instala e um bloqueio, por isso
  # e feito aqui: compila-se o passt actual para /usr/local/bin, que precede
  # /usr/bin no PATH — o libguestfs procura-o por PATH e passa a achar este.
  #
  # So quando ha um passt do SISTEMA e nao ha ja um em /usr/local/bin: nao se
  # instala o que ninguem usa, e nao se pisa uma build que o operador tenha
  # posto la. Falha ABERTO (warn e segue): um passt velho da um build sem rede
  # com erro claro, um instalador que morre aqui nao instala nada.
  if [ -x /usr/local/bin/passt ]; then
    skip imgbuild passt
  elif ! has_cmd passt; then
    skip imgbuild passt
  else
    step imgbuild passt "building a current passt (the packaged one never leases)..."
    PASST_SRC="$(mktemp -d)"
    if command -v git >/dev/null 2>&1 && command -v make >/dev/null 2>&1 && command -v cc >/dev/null 2>&1 \
       && git clone -q --depth 1 https://passt.top/passt "$PASST_SRC/passt" >/dev/null 2>&1 \
       && ( cd "$PASST_SRC/passt" && make -j"$(nproc 2>/dev/null || echo 2)" >/dev/null 2>&1 ) \
       && $SUDO install -m 0755 "$PASST_SRC/passt/passt" /usr/local/bin/passt 2>/dev/null; then
      stepok imgbuild passt
    else
      warn "could not build passt — a network image build may fail with a DNS error;\
 see https://passt.top/passt (build it and put it first in PATH)"
    fi
    rm -rf "$PASST_SRC"
  fi
fi

# ---------------------------------------------- `net capture` (opt-in, --dev)
# `delonix net capture` corre o `tcpdump` do PRÓPRIO HOST dentro da netns de um
# container — sem ele o comando recusa antes de qualquer nsenter, com o mesmo
# erro accionável que este passo evita. É uma ferramenta de DIAGNÓSTICO: quem
# só corre containers e VMs nunca lhe chama, por isso fica fora da instalação
# do utilizador final (`--with-netcapture` ou `--dev` instala-a). Falha ABERTO
# (aviso, nunca aborta o instalador) se o gestor de pacotes não o tiver.
if [ "$WITH_NETCAPTURE" = 1 ]; then
  optional_dep netcapture tcpdump tcpdump "delonix net capture"
else
  step netcapture tcpdump "skipped — diagnostics only (--with-netcapture installs it for \`delonix net capture\`)"
fi

# --------------------------------------- tuning de ESCALA (--production, opt-in)
# O bloco `99-delonix.conf` acima da correccao do que FALHA num host normal.
# Este da os limites que so se atingem em CARGA, e cada um foi escolhido por um
# modo de falha concreto e diagnosticavel — nada de folclore:
#
#   nf_conntrack_max — TODO o dataplane deste motor e nftables com conntrack
#     (o `ct state` das chains por-workload, o NAT do slirp). Cheio, o kernel
#     DROPA ligacoes novas e escreve "nf_conntrack: table full" no dmesg; do
#     lado da aplicacao parece perda de pacotes aleatoria.
#   neigh gc_thresh — a tabela ARP tem 1024 entradas por omissao. Um no com
#     muitas centenas de containers/VMs na SDN enche-a e o kernel comeca a
#     descartar vizinhos: trafego que funcionava para de funcionar por
#     intermitencia ("neighbour: arp_cache: neighbor table overflow").
#   ip_local_port_range — cada ligacao SAINTE por NAT consome uma porta
#     efemera. O default comeca em 32768 (~28k portas); um proxy ou um nó com
#     muito trafego de saida esgota-as e passa a dar EADDRNOTAVAIL.
#   pid_max / threads-max — muitos containers sao muitos processos; o default
#     de 32768 pids e baixo para um no denso.
#   file-max — fds a nivel do sistema (o limite por-processo trata-se abaixo).
#   tcp_max_syn_backlog + somaxconn — picos de ligacoes novas.
#   swappiness — trocar memoria de um container para disco degrada latencia de
#     forma dificil de diagnosticar; o kubelet ate exige swap desligado.
#
# LimitNOFILE/TasksMax vao para o `user@.service` porque em ROOTLESS os
# containers sao filhos dele: os limites do PAM/limits.conf de uma sessao SSH
# nao se aplicam ao que o systemd --user arranca.
if [ "$PRODUCTION" = 1 ]; then
  step kernel production "applying scale limits (conntrack/ARP/ports/fds/pids)..."
  $SUDO tee /etc/sysctl.d/99-delonix-production.conf >/dev/null <<'SYSCTL'
# Delonix Runtime — limites de ESCALA para um no de producao (install.sh --production).
# Reverter: rm este ficheiro e reiniciar (ou `sysctl --system`).
net.netfilter.nf_conntrack_max = 524288
net.ipv4.neigh.default.gc_thresh1 = 4096
net.ipv4.neigh.default.gc_thresh2 = 8192
net.ipv4.neigh.default.gc_thresh3 = 16384
net.ipv4.ip_local_port_range = 16384 65535
net.ipv4.tcp_max_syn_backlog = 8192
net.core.somaxconn = 8192
net.core.netdev_max_backlog = 16384
kernel.pid_max = 262144
kernel.threads-max = 1048576
fs.file-max = 2097152
vm.swappiness = 10
SYSCTL
  # `nf_conntrack_max` so existe depois de o modulo estar carregado, e o
  # `hashsize` NAO e um sysctl — e um parametro do modulo. Sem ele, subir o max
  # so alonga as cadeias do hash e a procura fica mais lenta em vez de escalar.
  $SUDO modprobe nf_conntrack 2>/dev/null || true
  printf 'options nf_conntrack hashsize=131072
'     | $SUDO tee /etc/modprobe.d/delonix-conntrack.conf >/dev/null
  printf 'nf_conntrack
' | $SUDO tee -a /etc/modules-load.d/delonix.conf >/dev/null
  if $SUDO sysctl -q -p /etc/sysctl.d/99-delonix-production.conf >/dev/null 2>&1; then
    stepok kernel production
  else
    warn "some production sysctls did not apply (module not loaded yet?) — they retry on next boot"
  fi

  # Limites do systemd --user: e sob ele que os containers rootless correm.
  step kernel user-limits "raising LimitNOFILE/TasksMax on user@.service..."
  $SUDO mkdir -p /etc/systemd/system/user@.service.d
  $SUDO tee /etc/systemd/system/user@.service.d/50-delonix-limits.conf >/dev/null <<'UNIT'
# Delonix Runtime — limites do systemd --user (install.sh --production).
# Em rootless os containers sao filhos do user@<uid>.service, por isso os
# limites de uma sessao PAM/SSH nao lhes chegam.
[Service]
LimitNOFILE=1048576
TasksMax=infinity
UNIT
  $SUDO systemctl daemon-reload 2>/dev/null || true
  stepok kernel user-limits
  warn "user@.service limits take effect on the NEXT login (or: systemctl restart user@$(id -u "$REAL_USER").service, which kills that user's running workloads)"
fi

# ----------------------------------- desempenho máximo (PERGUNTA, Enter = sim)
# Três pontos, cada um com a sua pergunta — ou tudo de uma vez com --performance:
#
#   1. CPU em modo performance. Medido num portátil Ryzen 9 (32 threads): governor
#      `powersave`, EPP `power` e perfil `power-saver` de fábrica. Nenhum sysctl
#      compensa isto — o CPU fica limitado a montante, por muito bem afinada que
#      a rede esteja. Custa consumo e calor, por isso é pergunta e não omissão.
#   2. THP em `madvise` (só as aplicações que o pedem recebem hugepages: o
#      `always` dá pausas de compactação a bases de dados) + irqbalance (espalha
#      as interrupções de rede/disco pelos cores em vez de as deixar num só).
#   3. Timer de GC do disco: `system prune --auto`, que abaixo do limiar não
#      toca em nada e nunca toca em volumes. Sem ele, um nó com carga contínua
#      enche o disco de imagens que ninguém usa.
#
# REVERSÍVEL: o serviço guarda o estado anterior e o `stop` repõe-no —
#     sudo systemctl disable --now delonix-performance
# O que o helper escreve (governor, EPP, THP, perfil) NÃO é um sysctl e por isso
# não sobrevive a um reboot sem o serviço: é ele que o reaplica a cada arranque.
if [ "$PERFORMANCE" != 0 ] && [ -d /run/systemd/system ]; then
  PERF_CPU=0; PERF_MEM=0; PERF_GC=0
  ask_yn "Set the CPU to performance mode (governor, EPP and power profile — more speed, more power draw and heat)?" && PERF_CPU=1
  ask_yn "Tune memory/interrupts (transparent hugepages=madvise, irqbalance)?" && PERF_MEM=1
  ask_yn "Schedule the disk GC timer (delonix system prune --auto at 75% full, never touches volumes)?" && PERF_GC=1

  if [ "$PERF_CPU" = 1 ] || [ "$PERF_MEM" = 1 ]; then
    step performance helper "installing /usr/local/sbin/delonix-performance..."
    $SUDO mkdir -p /etc/delonix /usr/local/sbin
    printf 'CPU=%s\nTHP=%s\n' "$PERF_CPU" "$PERF_MEM" | $SUDO tee /etc/delonix/performance.conf >/dev/null
    $SUDO tee /usr/local/sbin/delonix-performance >/dev/null <<'PERFSH'
#!/bin/sh
# Delonix Runtime — desempenho máximo (gerado pelo install.sh).
#   delonix-performance apply    guarda o estado actual e aplica
#   delonix-performance revert   repõe o que o apply guardou
# Reverter tudo: systemctl disable --now delonix-performance
CONF=${DELONIX_PERF_CONF:-/etc/delonix/performance.conf}
STATE=${DELONIX_PERF_STATE:-/var/lib/delonix-performance}
CPUDIR=${DELONIX_PERF_CPU:-/sys/devices/system/cpu}
THPF=${DELONIX_PERF_THP:-/sys/kernel/mm/transparent_hugepage/enabled}
PREV=$STATE/prev
CPU=0; THP=0
[ -r "$CONF" ] && . "$CONF"

# Um write que falha (governor que o driver não oferece, perfil indisponível) não
# pára o resto: cada ajuste é independente e o que não existe nesta máquina é
# simplesmente saltado.
put() { printf '%s' "$2" > "$1" 2>/dev/null; }

apply() {
  mkdir -p "$STATE" || exit 1
  # O estado guardado é o do ARRANQUE: um apply repetido não pode sobrescrevê-lo
  # com o que ele próprio já tinha escrito.
  if [ ! -e "$PREV" ]; then
    : > "$PREV.tmp"
    if [ "$CPU" = 1 ]; then
      for d in "$CPUDIR"/cpu[0-9]*/cpufreq; do
        [ -d "$d" ] || continue
        [ -r "$d/scaling_governor" ] && echo "gov $d $(cat "$d/scaling_governor")" >> "$PREV.tmp"
        [ -r "$d/energy_performance_preference" ] && echo "epp $d $(cat "$d/energy_performance_preference")" >> "$PREV.tmp"
      done
      if command -v powerprofilesctl >/dev/null 2>&1; then
        P=$(powerprofilesctl get 2>/dev/null) && [ -n "$P" ] && echo "ppd - $P" >> "$PREV.tmp"
      fi
    fi
    if [ "$THP" = 1 ] && [ -r "$THPF" ]; then
      # o ficheiro mostra «always [madvise] never»: o valor activo é o do []
      T=$(sed -n 's/.*\[\(.*\)\].*/\1/p' "$THPF")
      [ -n "$T" ] && echo "thp - $T" >> "$PREV.tmp"
    fi
    mv "$PREV.tmp" "$PREV"
  fi
  if [ "$CPU" = 1 ]; then
    # O perfil PRIMEIRO: o power-profiles-daemon reescreve governor e EPP ao
    # mudar de perfil, e o que se escrevesse antes ficava por cima do dele.
    command -v powerprofilesctl >/dev/null 2>&1 && powerprofilesctl set performance 2>/dev/null
    for d in "$CPUDIR"/cpu[0-9]*/cpufreq; do
      [ -d "$d" ] || continue
      case " $(cat "$d/scaling_available_governors" 2>/dev/null) " in
        *" performance "*) put "$d/scaling_governor" performance ;;
      esac
      case " $(cat "$d/energy_performance_available_preferences" 2>/dev/null) " in
        *" performance "*) put "$d/energy_performance_preference" performance ;;
      esac
    done
  fi
  if [ "$THP" = 1 ] && [ -w "$THPF" ]; then
    put "$THPF" madvise
  fi
  return 0
}

revert() {
  [ -r "$PREV" ] || exit 0
  # ppd primeiro, pela mesma razão do apply; os sysfs repostos a seguir mandam.
  while read -r kind path val; do
    [ "$kind" = ppd ] && command -v powerprofilesctl >/dev/null 2>&1 && powerprofilesctl set "$val" 2>/dev/null
  done < "$PREV"
  while read -r kind path val; do
    case "$kind" in
      gov) put "$path/scaling_governor" "$val" ;;
      epp) put "$path/energy_performance_preference" "$val" ;;
      thp) put "$THPF" "$val" ;;
    esac
  done < "$PREV"
  rm -f "$PREV"
  return 0
}

case "$1" in
  apply) apply ;;
  revert) revert ;;
  *) echo "usage: delonix-performance apply|revert" >&2; exit 2 ;;
esac
PERFSH
    $SUDO chmod 0755 /usr/local/sbin/delonix-performance
    $SUDO tee /etc/systemd/system/delonix-performance.service >/dev/null <<'UNIT'
[Unit]
Description=Delonix Runtime — CPU/memory performance mode (revert: systemctl disable --now delonix-performance)
After=power-profiles-daemon.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/sbin/delonix-performance apply
ExecStop=/usr/local/sbin/delonix-performance revert

[Install]
WantedBy=multi-user.target
UNIT
    $SUDO systemctl daemon-reload 2>/dev/null || true
    # `restart` e não `enable --now`: o serviço é oneshot com RemainAfterExit, e um
    # `--now` sobre um serviço já activo não volta a correr o apply — uma segunda
    # passagem do instalador com respostas diferentes ficava com o estado antigo
    # (medido numa VM: THP=1 no conf e o THP por mudar). O restart faz revert e
    # apply, por isso o estado guardado continua a ser o do arranque.
    if $SUDO systemctl enable delonix-performance.service >/dev/null 2>&1 \
       && $SUDO systemctl restart delonix-performance.service >/dev/null 2>&1; then
      stepok performance helper
    else
      warn "delonix-performance.service did not start — see: systemctl status delonix-performance"
    fi
    if [ "$PERF_CPU" = 1 ]; then
      GOV=$(cat /sys/devices/system/cpu/cpu0/cpufreq/scaling_governor 2>/dev/null || echo n/a)
      step performance cpu "governor now: $GOV"
      if [ "$GOV" = n/a ]; then
        warn "this machine exposes no CPU frequency control (a VM, or a driver without cpufreq) — nothing to set for the CPU"
      elif [ "$GOV" != performance ]; then
        warn "the governor is '$GOV', not 'performance' (this driver may not offer it) — check: cpupower frequency-info"
      fi
    fi
  fi

  if [ "$PERF_MEM" = 1 ]; then
    optional_dep performance irqbalance irqbalance "spreading interrupts across cores"
    has_cmd irqbalance && $SUDO systemctl enable --now irqbalance.service >/dev/null 2>&1 || true
  fi

  if [ "$PERF_GC" = 1 ]; then
    step performance gc "installing the disk GC user timer..."
    GC_BIN="${BIN_DIR:-/usr/local/bin}/delonix"
    $SUDO mkdir -p /etc/systemd/user
    # ExecStartPre: num utilizador que ainda não correu nada o directório de estado
    # não existe, e o `system prune --auto` RECUSA-SE a actuar às cegas (é o certo:
    # sem poder medir o disco não reclama). Medido numa VM acabada de instalar: o
    # serviço falhava com exit 1 a cada hora até ao primeiro `delonix run`. `$$` é
    # o escape do systemd para o `$` literal que o `sh -c` tem de ver.
    $SUDO tee /etc/systemd/user/delonix-gc.service >/dev/null <<'UNIT'
[Unit]
Description=Delonix Runtime — reclaim disk when it passes 75% (never touches volumes)

[Service]
Type=oneshot
ExecStartPre=/bin/sh -c 'mkdir -p "$${XDG_DATA_HOME:-$$HOME/.local/share}/delonix"'
ExecStart=@GC_BIN@ system prune --auto --threshold 75
UNIT
    $SUDO sed -i "s|@GC_BIN@|$GC_BIN|" /etc/systemd/user/delonix-gc.service
    $SUDO tee /etc/systemd/user/delonix-gc.timer >/dev/null <<'UNIT'
[Unit]
Description=Delonix Runtime — disk GC check

[Timer]
OnCalendar=hourly
RandomizedDelaySec=300
Persistent=true

[Install]
WantedBy=timers.target
UNIT
    # --global: vale para o utilizador de qualquer sessão, sem precisar do bus do
    # utilizador (que não existe quando isto corre sob sudo).
    if $SUDO systemctl --global enable delonix-gc.timer >/dev/null 2>&1; then
      stepok performance gc
      msg "GC timer active from the next login (linger keeps it running afterwards); undo: sudo systemctl --global disable delonix-gc.timer"
    else
      warn "could not enable delonix-gc.timer — enable it with: sudo systemctl --global enable delonix-gc.timer"
    fi
  fi
elif [ "$PERFORMANCE" = 1 ]; then
  warn "--performance needs systemd (/run/systemd/system) — skipped"
fi

# ------------------------------------------------ completion (bash/zsh/fish)
#
# Era só bash. A completion deste motor é DINÂMICA (`clap_complete`'s engine):
# o script registado apenas chama o binário de volta, por isso o mesmo mecanismo
# serve as três shells e sugere nomes de containers/imagens/volumes/VMs reais,
# lidos do estado em disco — não uma lista congelada na instalação.
#
# Cada shell é best-effort e independente: um host sem zsh não é motivo para
# falhar a instalação, e um directório em falta é a forma normal de dizer "esta
# shell não está cá".
if [ "$WITH_BINARY" = 1 ] && [ -x "$BIN_DIR/delonix" ]; then
  _comp_installed=""
  if [ -d /etc/bash_completion.d ]; then
    "$BIN_DIR/delonix" completion shell bash 2>/dev/null | $SUDO tee /etc/bash_completion.d/delonix >/dev/null \
      && _comp_installed="bash"
  fi
  for _zdir in /usr/share/zsh/site-functions /usr/local/share/zsh/site-functions; do
    if [ -d "$_zdir" ]; then
      # O ficheiro TEM de se chamar `_delonix`: o zsh procura a função de
      # completion pelo nome do ficheiro no `fpath`, e um nome diferente é
      # carregado por ninguém — falha silenciosa clássica desta integração.
      "$BIN_DIR/delonix" completion shell zsh 2>/dev/null | $SUDO tee "$_zdir/_delonix" >/dev/null \
        && _comp_installed="$_comp_installed zsh"
      break
    fi
  done
  for _fdir in /usr/share/fish/vendor_completions.d /usr/local/share/fish/vendor_completions.d; do
    if [ -d "$_fdir" ]; then
      "$BIN_DIR/delonix" completion shell fish 2>/dev/null | $SUDO tee "$_fdir/delonix.fish" >/dev/null \
        && _comp_installed="$_comp_installed fish"
      break
    fi
  done
  [ -n "$_comp_installed" ] && stepok binary "completion ($_comp_installed)"
  [ -z "$_comp_installed" ] && warn "no completion directory found — register it by hand: delonix completion shell bash >> ~/.bashrc"
fi

# --------------------------------------- realce de sintaxe do VMfile (editores)
#
# Um `VMfile` não tem extensão (como um Dockerfile), por isso nenhum editor o
# reconhece sozinho. Sem realce, o erro que o parser recusa — ele falha FECHADO
# numa instrução que não conhece — parece texto igual a todo o resto até ao
# momento do build.
#
# Os ficheiros saem do BINÁRIO (`delonix syntax`), não deste script: o uso
# documentado é `curl … | bash`, que não tem repositório de onde copiar, e uma
# gramática guardada noutro sítio afasta-se do parser que devia descrever.
#
# Cada editor é best-effort e independente, como as completions: uma directoria
# que não existe é a forma normal de dizer "este editor não está cá".
if [ "$WITH_BINARY" = 1 ] && [ -x "$BIN_DIR/delonix" ]; then
  _syn=""
  # vim/neovim: leem `syntax/` + `ftdetect/` da sua própria directoria. As duas
  # metades são precisas — o `ftdetect` é o que liga o filetype ao nome VMfile,
  # e sem ele o `syntax/` fica instalado sem nunca ser aplicado a nada.
  for _vdir in "$REAL_HOME/.vim" "$REAL_HOME/.config/nvim"; do
    if [ -d "$_vdir" ] && "$BIN_DIR/delonix" syntax vim --dir "$_vdir" >/dev/null 2>&1; then
      if [ "$(id -u)" = 0 ]; then
        chown -R "$REAL_USER" "$_vdir/syntax" "$_vdir/ftdetect" 2>/dev/null || true
      fi
      _syn="$_syn $(basename "$_vdir")"
    fi
  done
  # VS Code: uma extensão é uma directoria dentro de `extensions/`. Fica activa
  # na próxima janela.
  for _cdir in "$REAL_HOME/.vscode/extensions" "$REAL_HOME/.vscode-server/extensions"; do
    if [ -d "$_cdir" ] && "$BIN_DIR/delonix" syntax vscode --dir "$_cdir/delonix.vmfile-0.1.0" >/dev/null 2>&1; then
      if [ "$(id -u)" = 0 ]; then
        chown -R "$REAL_USER" "$_cdir/delonix.vmfile-0.1.0" 2>/dev/null || true
      fi
      _syn="$_syn vscode"
    fi
  done
  if [ -n "$_syn" ]; then
    stepok binary "VMfile syntax ($_syn)"
  else
    warn "no editor directory found for the VMfile syntax — install it by hand: delonix syntax vim --dir ~/.vim"
  fi
fi

# ------------------------------------------------------------------- manpages
#
# `man delonix-container-run` é como se lê um manual quando não se tem a CLI à
# frente. As páginas são GERADAS pelo próprio binário (`delonix man --dir`), por
# isso são sempre as deste binário e não as de uma versão anterior que ficou no
# sistema.
#
# `mandb` a seguir, senão o `man` não as encontra por nome até ao próximo cron
# diário — e "instalei e não funciona" é indistinguível de não ter instalado.
if [ "$WITH_BINARY" = 1 ] && [ -x "$BIN_DIR/delonix" ]; then
  case "$BIN_DIR" in
    "$REAL_HOME"/*) _mandir="$REAL_HOME/.local/share/man"; _mansudo="" ;;
    *)              _mandir="/usr/local/share/man";        _mansudo="$SUDO" ;;
  esac
  if $_mansudo mkdir -p "$_mandir/man1" 2>/dev/null \
     && "$BIN_DIR/delonix" man --dir "$TMP/man" >/dev/null 2>&1 \
     && $_mansudo cp "$TMP"/man/man1/*.1 "$_mandir/man1/" 2>/dev/null; then
    stepok binary "man pages -> $_mandir/man1"
    $_mansudo mandb -q >/dev/null 2>&1 || true
  else
    warn "could not install the man pages (generate them by hand: delonix man --dir ~/.local/share/man)"
  fi
fi

# ------------------------------------------------- delegação de cgroup (limites)
# SEM ISTO, `-m`/`--cpus`/`--pids-limit` são silenciosamente inertes.
#
# Medido numa VM limpa, por SSH normal, com `-m 128M --cpus 0.5`:
#
#     cgroup: /user.slice/user-1000.slice/session-40.scope   (partilhado com sshd)
#     memory.max=max  cpu.max=max  pids.max=max
#
# A causa é uma regra do cgroup v2, não um bug do motor: um scope de sessão SSH é
# IRMÃO de `user@<uid>.service`, não filho, e migrar um pid entre os dois exige
# escrever o `cgroup.procs` do antepassado comum (`user-<uid>.slice`), que é da
# root. O motor avisa quando isto acontece, mas um aviso não é um limite.
#
# `enable-linger` garante que o `user@<uid>.service` existe e persiste mesmo sem
# sessão aberta — é o pré-requisito para qualquer uso não interactivo (cron, CI,
# um serviço de utilizador). É o mesmo requisito que o Podman rootless tem.
if command -v loginctl >/dev/null 2>&1 && [ -n "$REAL_USER" ]; then
  if loginctl show-user "$REAL_USER" -p Linger 2>/dev/null | grep -q 'Linger=yes'; then
    skip rootless linger
  else
    step rootless linger "enabling systemd lingering for $REAL_USER..."
    $SUDO loginctl enable-linger "$REAL_USER" 2>/dev/null \
      && stepok rootless linger \
      || step rootless linger "could not enable (non-fatal; affects non-interactive use only)"
  fi
fi

# ------------------------------------------------ ACTIVAR a delegação de cgroup
# Escrever o drop-in é a diferença entre avisar e resolver. Um aviso deixa o
# utilizador com um problema de pesquisa cuja resposta está espalhada por
# metades: quase toda a documentação online cobre o `user@.service` e esquece
# que uma sessão de login é IRMÃ dele.
#
# `Delegate=cpu cpuset io memory pids` e NÃO `Delegate=yes`: medido neste host,
# o `yes` produziu apenas `memory pids`. Isso passa em todas as verificações que
# o motor faz e mata um nó `kindest/node` no arranque
# (`UserNS: cpu controller needs to be delegated`) — uma delegação parcial que
# se lê como completa é pior do que nenhuma.
DELEGATE_DROPIN=/etc/systemd/system/user@.service.d/50-delonix-delegate.conf
if [ "$WITH_DELEGATE" = 1 ] && [ "$USER_INSTALL" != 1 ] && [ -d /run/systemd/system ]; then
  # A distro pode já delegar o `cpu` por omissão — o Ubuntu 24.04 traz
  # `Delegate=pids memory cpu` no `user@.service`. Escrever um drop-in por cima
  # disso é mexer no /etc de toda a máquina para repetir o que já lá está, e
  # dá a impressão de ter resolvido um problema que o utilizador continua a ter
  # (o que costuma faltar é o `cpu` chegar ao slice de ONDE ele corre, não a
  # delegação em si). Perguntar é uma linha; a alternativa é uma alteração
  # global inútil.
  _u_deleg=$(systemctl cat user@.service 2>/dev/null | sed -n 's/^Delegate=//p' | tail -1)
  if [ -f "$DELEGATE_DROPIN" ]; then
    skip rootless delegation
  elif [ "$_u_deleg" = yes ] || case " $_u_deleg " in *" cpu "*) true ;; *) false ;; esac; then
    skip rootless delegation
    printf '[skip] %s\n' "user@.service already delegates: $_u_deleg (no drop-in needed)"
  elif [ -z "$SUDO" ] && [ "$(id -u)" != 0 ]; then
    warn "no sudo: skipping the cgroup delegation drop-in (resource limits will be inert)"
  else
    step rootless delegation "delegating cgroup controllers to user@.service..."
    $SUDO mkdir -p /etc/systemd/system/user@.service.d 2>/dev/null || true
    if $SUDO tee "$DELEGATE_DROPIN" >/dev/null <<'DELEGATE'
# Delonix Runtime — written by install.sh.
#
# Gives each user's systemd manager a delegated cgroup subtree, so rootless
# containers can actually carry --memory/--cpus/--pids-limit, and so a
# Kubernetes node can boot (its entrypoint refuses without `cpu`).
#
# The controllers are NAMED rather than `Delegate=yes`: on some hosts `yes`
# yields only `memory pids`, which passes every check and still kills a node.
#
# Revert: rm this file && systemctl daemon-reload
[Service]
Delegate=cpu cpuset io memory pids
DELEGATE
    then
      $SUDO systemctl daemon-reload 2>/dev/null || true
      stepok rootless delegation
      NEED_RELOGIN=1
    else
      warn "could not write $DELEGATE_DROPIN — resource limits will be inert"
    fi
  fi
fi

# ----------------------------------------------------------------- verificação
msg "verifying the installation..."
FAIL=0
check() { # $1 descrição, $2.. comando
  local desc="$1"; shift
  if "$@" >/dev/null 2>&1; then stepok verify "$desc"; else
    printf '[verify] %s: %sFAILED%s\n' "$desc" "$C_ERR" "$C_0"; FAIL=1
  fi
}
[ "$WITH_BINARY" = 1 ] && check "delonix ($("$BIN_DIR/delonix" --version 2>/dev/null || echo '?'))" "$BIN_DIR/delonix" --version
check "slirp4netns"                    has_cmd slirp4netns
check "newuidmap"                      has_cmd newuidmap
check "newuidmap privileged"           sh -c 'nm=$(command -v newuidmap) && { [ -u "$nm" ] || getcap "$nm" 2>/dev/null | grep -q cap_setuid; }'
check "nft"                            has_cmd nft
check "subuid range for $REAL_USER"    grep -q "^$REAL_USER:" /etc/subuid
check "subgid range for $REAL_USER"    grep -q "^$REAL_USER:" /etc/subgid
check "/dev/net/tun"                   test -e /dev/net/tun
if [ "$NEED_GPU_PROOF" = 1 ]; then
  check "CDI spec (--gpus all)"        sh -c 'ls /etc/cdi/*.yaml /etc/cdi/*.json /var/run/cdi/*.yaml /var/run/cdi/*.json >/dev/null 2>&1'
fi
# Where the host restricts unprivileged userns, only the delonix profile
# grants them, and a bare `unshare` is not under it: the check would fail on
# every Ubuntu 23.10+ host while the engine works. Ask through the profile.
if [ "$(sysctl -n kernel.apparmor_restrict_unprivileged_userns 2>/dev/null || echo 0)" = 1 ] \
   && command -v aa-exec >/dev/null 2>&1; then
  check "user namespaces (through the delonix AppArmor profile)" aa-exec -p delonix -- unshare -r -n true
else
  check "user namespaces"              unshare -r -n true
fi
if [ "$WITH_VM" = 1 ]; then
  check "VM backend (cloud-hypervisor or virsh)" sh -c 'command -v cloud-hypervisor || command -v virsh'
fi

# The default provider as the INSTALLED binary reads it from the file — not the
# file's text, which proves only that a file was written. A binary older than
# ADR-0054 answers `none (auto-detection…)`: said, not failed, because the
# file takes effect as soon as that binary is upgraded.
if [ "$WITH_VM" = 1 ] && [ -n "${PROVIDERS_FILE:-}" ] && [ -r "${PROVIDERS_FILE:-}" ] && [ -x "$BIN_DIR/delonix" ]; then
  _pc_want=$(sed -n 's/^defaultProvider:[[:space:]]*//p' "$PROVIDERS_FILE" | head -1)
  _pc_got=$(DELONIX_PROVIDERS_CONFIG="$PROVIDERS_FILE" "$BIN_DIR/delonix" vm default-backend 2>/dev/null | head -1)
  if [ -n "$_pc_want" ] && [ "$_pc_got" = "$_pc_want" ]; then
    stepok verify "default VM provider ($_pc_want, from $PROVIDERS_FILE)"
  elif printf '%s' "$_pc_got" | grep -q '^none'; then
    warn "this delonix predates providers.yaml (ADR-0054) — $PROVIDERS_FILE takes effect after upgrading it"
  else
    printf '[verify] %s: %sFAILED%s (the binary answers %s)\n' "default VM provider ($_pc_want)" "$C_ERR" "$C_0" "${_pc_got:-nothing}"; FAIL=1
  fi
fi

# Testa a delegação DE VERDADE — cria um cgroup filho e tenta activar os
# controladores. `cat /sys/fs/cgroup/.../cgroup.controllers` não chega: o
# controlador pode estar listado e a migração continuar proibida.
CGROUP_DELEGATED=0
if [ "$(stat -fc %T /sys/fs/cgroup 2>/dev/null)" = cgroup2fs ]; then
  _cg=$(sed -n 's|^0::||p' /proc/self/cgroup 2>/dev/null)
  _probe="/sys/fs/cgroup${_cg}/.delonix-probe"
  if mkdir -p "$_probe" 2>/dev/null &&
     printf '+memory' > "/sys/fs/cgroup${_cg}/cgroup.subtree_control" 2>/dev/null; then
    CGROUP_DELEGATED=1
    printf '\055memory' > "/sys/fs/cgroup${_cg}/cgroup.subtree_control" 2>/dev/null || true
  fi
  rmdir "$_probe" 2>/dev/null || true
fi
# QUAIS controladores, não só "há delegação". A sonda acima responde "consigo
# criar um filho e mexer no subtree_control" — necessário, e cego ao que
# interessa: um host com `memory pids` delegados passa nela e não arranca um nó
# Kubernetes. Mesmo ponto cego que o `delonix system setup` teve até à v0.43.1.
CGROUP_HAVE=$(cat "/sys/fs/cgroup$(sed -n 's|^0::||p' /proc/self/cgroup 2>/dev/null)/cgroup.controllers" 2>/dev/null || true)
CGROUP_MISSING=""
for _c in cpu cpuset io memory pids; do
  case " $CGROUP_HAVE " in *" $_c "*) ;; *) CGROUP_MISSING="$CGROUP_MISSING $_c" ;; esac
done
if [ "$CGROUP_DELEGATED" = 1 ] && [ -z "$CGROUP_MISSING" ]; then
  stepok verify "cgroup delegation (resource limits apply)"
elif [ "$CGROUP_DELEGATED" = 1 ]; then
  printf '[verify] %s: %sPARTIAL%s (have:%s · missing:%s)\n' \
    "cgroup delegation" "$C_WARN" "$C_0" " ${CGROUP_HAVE:-none}" "$CGROUP_MISSING"
else
  printf '[verify] %s: %sNOT DELEGATED%s\n' "cgroup delegation" "$C_WARN" "$C_0"
fi

# The page of the release that was installed. `latest` is not a tag: printing
# `releases/tag/latest` gave a 404 on every default install (measured with curl
# on 2026-10-21). With `latest`, the installed binary says which release it is;
# when it cannot (not installed, not runnable), `releases/latest` is the page
# GitHub redirects to the newest one.
release_page_url() { # <repo> <requested version> <installed delonix binary>
  local repo="$1" version="$2" bin="$3" ver=""
  if [ "$version" != latest ]; then
    echo "https://github.com/$repo/releases/tag/$version"
    return
  fi
  if [ -x "$bin" ]; then
    ver=$("$bin" --version 2>/dev/null | head -1 | grep -oE '[0-9]+\.[0-9]+\.[0-9]+' | head -1 || true)
  fi
  if [ -n "$ver" ]; then
    echo "https://github.com/$repo/releases/tag/v$ver"
  else
    echo "https://github.com/$repo/releases/latest"
  fi
}

echo
if [ "$FAIL" = 0 ]; then
  msg "ready"
  echo "    delonix container run -d -p 8080:80 nginx && curl localhost:8080"
  echo
  msg "downloads and documentation:"
  echo "    $(release_page_url "$REPO" "$VERSION" "${BIN_DIR:-}/delonix")"
else
  warn "installation finished with warnings — review the FAILED lines above"
fi

if [ "$CGROUP_DELEGATED" = 1 ] && [ -n "$CGROUP_MISSING" ]; then
  echo
  warn "delegation is PARTIAL:$CGROUP_MISSING not delegated"
  cat <<CGPART
    Container limits work, but \`delonix cluster create\` (kind mode) will not:
    a Kubernetes node's entrypoint refuses to boot without the \`cpu\` controller
    (\`UserNS: cpu controller needs to be delegated\`).

    The drop-in this installer writes fixes it — it takes effect on the NEXT
    login, because a running user@.service keeps the old setting:

        $DELEGATE_DROPIN

    Log out and back in, then check with:  delonix system setup
CGPART
fi
if [ "$CGROUP_DELEGATED" != 1 ]; then
  echo
  warn "resource limits (-m / --cpus / --pids-limit) will NOT be applied from this shell"
  cat <<'CGHINT'
    This shell has no delegated cgroup, so the engine cannot create one to put a
    container in. It is a cgroup v2 rule, not a limitation of Delonix: an SSH
    session scope is a SIBLING of user@<uid>.service, and moving a process
    between them needs write access to a cgroup owned by root. Rootless Podman
    has exactly the same requirement.

    Namespace and seccomp isolation are unaffected — only the resource ceilings.

    Run workloads inside a delegated scope:

        systemd-run --user --scope -p Delegate=yes -- delonix container run ...

    …or, for anything long-lived, from a systemd USER unit (which already gets a
    delegated cgroup):

        systemctl --user edit --force --full delonix-app.service
        # [Service]
        # Delegate=yes
        # ExecStart=/usr/local/bin/delonix container run ...

    Verify it took effect:

        systemd-run --user --scope -p Delegate=yes -- \
          delonix container run -d --name t -m 128M alpine sleep 60
        # memory.max should read 134217728, not "max"
CGHINT
fi
if [ "$NEED_RELOGIN" = 1 ]; then
  warn "log out and back in (or run 'newgrp kvm') for the new group memberships to take effect"
fi
if [ "$NEED_GPU_PROOF" = 1 ]; then
  echo
  msg "GPU configured — prove it end to end (this pulls a ~80MB image, which is why the installer does not do it for you):"
  cat <<'GPUPROOF'
    delonix container run --rm --gpus all ubuntu:24.04 nvidia-smi

    It must print the driver table. If it prints `nvidia-smi: not found`, the
    engine is older than the fix for CDI top-level containerEdits — the whole
    driver (nvidia-smi and every library) lives there, not in the per-device
    entries, and an engine that reads only the latter hands the container
    /dev/nvidia0 and nothing else.
GPUPROOF
fi

}  # fim do bloco de protecção contra download truncado (ver o topo do ficheiro)
