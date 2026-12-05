#!/bin/sh
# install-dev.sh — instalador do Delonix Runtime para quem o DESENVOLVE ou
# constrói imagens de VM com ele.
#
#   curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-dev.sh | sh
#
# Não é um segundo instalador: é um INVÓLUCRO que corre o install.sh oficial
# com `--dev`. Toda a maquinaria — detecção de distro, pkg_install, verificação
# da assinatura da release, sudo, uninstall — vive num ficheiro só, para que os
# dois caminhos não divirjam. Qualquer flag que passares aqui segue para lá:
#
#   sh install-dev.sh --version v0.2.1 --no-gpu
#
# O QUE O `--dev` ACRESCENTA ao instalador do utilizador final:
#
#   construção de imagens de VM   libguestfs-tools, isc-dhcp-client, o chmod
#                                 que torna /boot/vmlinuz-* legível, e um passt
#                                 actual compilado (o empacotado no Ubuntu
#                                 24.04 é de Fev-2024 e não fala com este qemu)
#   libvirt + qemu-system         o backend de RECURSO de VMs (o motor prefere
#                                 o Cloud Hypervisor, que o install.sh já põe)
#   delonix-cri                   o shim de CRI, para um nó Kubernetes
#   GPU                           nvidia-container-toolkit, grupo render
#   tuning de kernel              os sysctls/módulos de escala
#   tcpdump                       para `delonix net capture`
#   perguntas de desempenho       governor do CPU, THP, timer de GC
#
# Para VER o que isso é neste host sem instalar nada:
#   sh install-dev.sh --print-plan
#
# POSIX `sh` de propósito, ao contrário do install.sh: um invólucro tem de
# correr em qualquer shell que alguém use no pipe. É ele que invoca o install.sh
# com `bash`, que é o que esse precisa.
set -eu

REPO=https://github.com/ngolacloud/delonix
TAG=latest

# Uma `--version vX` tem de escolher a MESMA versão do install.sh, senão o
# invólucro descarregava o instalador de `latest` para instalar um binário
# antigo. A flag segue também para o install.sh (não é consumida aqui).
prev=""
for a in "$@"; do
  [ "$prev" = --version ] && TAG="$a"
  prev="$a"
done

# 1) O install.sh ao lado deste ficheiro, quando há um: um checkout de código,
#    ou uma release descarregada por inteiro. Evita a rede e usa exactamente a
#    versão que está aqui. `$0` só serve para isto se for mesmo um caminho
#    legível — num `curl | sh` é "sh" ou "-".
SELF_DIR=""
case "$0" in
  */*) [ -r "$0" ] && SELF_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd) ;;
esac

if [ -n "$SELF_DIR" ] && [ -r "$SELF_DIR/install.sh" ]; then
  echo "install-dev: running the install.sh beside this script ($SELF_DIR/install.sh) with --dev"
  exec bash "$SELF_DIR/install.sh" --dev "$@"
fi

# 2) Senão, o install.sh da release. É o mesmo canal de confiança por que este
#    ficheiro chegou (HTTPS ao GitHub Releases), e o install.sh verifica depois
#    a assinatura do binário que instala — essa parte não é dispensada.
if [ "$TAG" = latest ]; then
  URL="$REPO/releases/latest/download/install.sh"
else
  URL="$REPO/releases/download/$TAG/install.sh"
fi

command -v curl >/dev/null 2>&1 || { echo "install-dev: curl is required" >&2; exit 1; }
command -v bash >/dev/null 2>&1 || { echo "install-dev: bash is required (install.sh uses 'set -o pipefail')" >&2; exit 1; }

TMP=$(mktemp) || { echo "install-dev: could not create a temporary file" >&2; exit 1; }
trap 'rm -f "$TMP"' EXIT INT HUP TERM
echo "install-dev: fetching $URL"
curl -fsSL -o "$TMP" "$URL" || { echo "install-dev: could not download install.sh from $URL" >&2; exit 1; }
# Um ficheiro truncado (rede a cair a meio) é um instalador cortado ao meio: a
# verificação é a mesma que o install.sh faz a si próprio com o brace-guard,
# feita aqui antes de o correr.
head -1 "$TMP" | grep -q '^#!/usr/bin/env bash' \
  || { echo "install-dev: what came back from $URL is not install.sh (truncated or wrong URL)" >&2; exit 1; }
tail -1 "$TMP" | grep -q '^}' \
  || { echo "install-dev: the downloaded install.sh is truncated (the download was cut short) — retry" >&2; exit 1; }
# A release ANTERIOR ao corte não conhece o `--dev`, e o install.sh morria com
# «unknown flag: --dev» — um erro sobre uma flag que o utilizador não escreveu.
# Visto aqui, diz-se o que se passa e o que fazer.
grep -q -- '--dev)' "$TMP" || {
  echo "install-dev: the install.sh published at $TAG predates the installer split and has no --dev." >&2
  echo "install-dev: install the parts you need with the flags it does have, e.g." >&2
  echo "  curl -fsSL $URL | bash -s -- --with-image-build --with-cri" >&2
  echo "install-dev: or run install-dev.sh from a checkout of this repository, which uses the install.sh beside it." >&2
  exit 1
}

# Sem `exec` aqui, ao contrário do caminho do ficheiro vizinho: um `exec`
# substitui este shell e o trap de EXIT nunca correria, deixando o instalador
# descarregado no /tmp. Corre-se normalmente e devolve-se o rc dele.
rc=0
bash "$TMP" --dev "$@" || rc=$?
exit "$rc"
