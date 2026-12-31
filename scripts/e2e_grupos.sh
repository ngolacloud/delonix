#!/usr/bin/env bash
# E2E por grupo de comando — o que o `scripts/e2e.sh` não cobria (2026-12-08).
#
# Seis lentes sobre os grupos da CLI: as folhas que NENHUMA bateria executava,
# a semântica contra docker/podman, rede/DNS, segurança, carga e a frota
# (node-ca/node-enroll). Cada defeito confirmado entra como `xfail` com o nome do
# achado (reports/e2e-grupos-2026-12-08.md): chumba o portão no dia em que
# PASSAR, para a marca sair no mesmo commit da correcção.
#
#   scripts/e2e_grupos.sh "$CARGO_TARGET_DIR/release/delonix"
#
# Os MESMOS cinco irmãos do e2e.sh têm de estar ao lado do binário (ver o
# cabeçalho de lá) — o `serve node-enroll` e o `node-enroll` são do `delonix`,
# mas o resto da bateria não depende de mais nenhum.
#
# ## Isolamento — a mesma regra do e2e.sh
#
# Redirecciona DELONIX_ROOT E DELONIX_NET_RUNTIME_DIR, sempre os dois. Mesmo
# assim, bridges e regras nft são do HOSPEDEIRO: corre-se numa VM descartável
# (foi medida numa vm-base ubuntu-24.04, 4 vCPU/8G), nunca num host com
# produção. A secção de segurança cria um servidor HTTP em 127.0.0.1 e ficheiros
# isco fora do root, e apaga-os no fim.
#
# ## Contrato de saída (igual ao e2e.sh)
#
#   FAIL > 0 -> 1 · XPASS > 0 -> 1 · SKIP e XFAIL -> 0, em blocos próprios.
#   O JSONL fica em $OUT/results.jsonl e conta para o ratchet de folhas:
#     scripts/cli_exec_ratchet.py --from-results <e2e>/results.jsonl $OUT/results.jsonl
set -uo pipefail
BIN="${1:-$(cd "$(dirname "$0")/.." && pwd)/target/debug/delonix}"
case "$BIN" in */*) BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")" ;; esac
OUT="${OUT:-/tmp/delonix-e2e-grupos}"
mkdir -p "$OUT"; : >"$OUT/results.jsonl"
export DELONIX_ROOT="${DELONIX_ROOT:-$OUT/root}"
export DELONIX_NET_RUNTIME_DIR="${DELONIX_NET_RUNTIME_DIR:-/tmp/dlxg-$$}"
mkdir -p "$DELONIX_ROOT" "$DELONIX_NET_RUNTIME_DIR"
if [[ ${#DELONIX_NET_RUNTIME_DIR} -gt 80 ]]; then
  echo "FATAL: DELONIX_NET_RUNTIME_DIR tem ${#DELONIX_NET_RUNTIME_DIR} bytes (limite AF_UNIX)" >&2; exit 2
fi
IMG="${E2E_IMAGE:-docker.io/library/busybox:1.36}"
T="g$$"
W="$OUT/w"; mkdir -p "$W"
PASS=0; FAIL=0; SKIP=0; XFAIL=0; XPASS=0
declare -a FAILED=() SKIPPED=() XFAILED=() XPASSED=()

_rec() {  # name verdict rc cmd output [achado]
  python3 -c 'import json,sys
o=sys.argv[5]
if len(o)>4000: o=o[:1000]+"\n[...]\n"+o[-3000:]
d=dict(name=sys.argv[1],verdict=sys.argv[2],rc=int(sys.argv[3]),cmd=sys.argv[4],output=o)
if len(sys.argv)>6: d["achado"]=sys.argv[6]
print(json.dumps(d))' "$@" >>"$OUT/results.jsonl"
}
_judge() {  # expect rc -> 0 se cumpre
  case "$1" in ok) (( $2 == 0 ));; fail) (( $2 != 0 ));; *) (( $2 == $1 ));; esac
}
check() {  # nome esperado(ok|fail|N) cmd...
  local name="$1" exp="$2"; shift 2; local out rc
  out="$(timeout "${TO:-180}" "$@" 2>&1)"; rc=$?
  if _judge "$exp" "$rc"; then
    PASS=$((PASS+1)); _rec "$name" PASS "$rc" "$*" "$out"; echo "  PASS  $name"
  else
    FAIL=$((FAIL+1)); FAILED+=("$name"); _rec "$name" FAIL "$rc" "$*" "$out"
    echo "  FAIL  $name  (rc=$rc, esperado=$exp)"; echo "        \$ $*"; sed 's/^/        | /' <<<"$out" | tail -8
  fi
}
xfail() {  # nome achado esperado cmd... — o esperado é o comportamento CERTO
  local name="$1" ach="$2" exp="$3"; shift 3; local out rc
  out="$(timeout "${TO:-180}" "$@" 2>&1)"; rc=$?
  if _judge "$exp" "$rc"; then
    XPASS=$((XPASS+1)); XPASSED+=("$name [$ach]"); _rec "$name" XPASS "$rc" "$*" "$out" "$ach"
    echo "  XPASS $name  [$ach] — o defeito foi corrigido: tirar a marca"
  else
    XFAIL=$((XFAIL+1)); XFAILED+=("$name [$ach]"); _rec "$name" XFAIL "$rc" "$*" "$out" "$ach"
    echo "  XFAIL $name  [$ach]"
  fi
}
skip() { SKIP=$((SKIP+1)); SKIPPED+=("$1 — $2"); echo "  SKIP  $1 — $2"
  python3 -c 'import json,sys;print(json.dumps(dict(name=sys.argv[1],verdict="SKIP",reason=sys.argv[2])))' "$1" "$2" >>"$OUT/results.jsonl"; }
section() { echo; echo "=== $1 ==="; }
quiet() { "$@" >/dev/null 2>&1; }

# --- o JSON nativo: não há `inspect --format` (finding parity-format-filter) ---------
_cj() { "$BIN" container inspect "$1" 2>/dev/null | python3 -c "import json,sys
try:
    d=json.load(sys.stdin); d=d[0] if isinstance(d,list) else d; v=d.get(sys.argv[1]); print('' if v is None else v)
except Exception: print('')" "$2"; }
ipof() { _cj "$1" ip; }
stof() { _cj "$1" status | tr 'A-Z' 'a-z'; }
names() { "$BIN" ps ${1:-} -o json 2>/dev/null | python3 -c "import json,sys
try: [print(c.get('name','')) for c in json.load(sys.stdin)]
except Exception: pass"; }
netfield() { "$BIN" network inspect "$1" 2>/dev/null | awk -v k="$2:" '$1==k{print $2}'; }
export BIN; export -f _cj ipof stof names netfield

cleanup() {
  for c in $(names -a | grep "^$T-" || true); do quiet "$BIN" rm -f "$c"; done
  "$BIN" pod rm -f "$T-pod" >/dev/null 2>&1 || true
  for n in $("$BIN" network ls 2>/dev/null | awk -v p="$T-" 'index($1,p)==1{print $1}'); do quiet "$BIN" network rm "$n"; done
  [[ -n "${HTTPD_PID:-}" ]] && kill "$HTTPD_PID" 2>/dev/null
  [[ -n "${ENROLL_PID:-}" ]] && kill "$ENROLL_PID" 2>/dev/null
  quiet "$BIN" net netns down
}
trap cleanup EXIT

if ! "$BIN" pull "$IMG" >/dev/null 2>&1; then
  echo "FATAL: sem a imagem $IMG (rede?) — nenhuma secção é exercitável" >&2; exit 2
fi

########################################################################
section "container: as folhas canónicas que nenhuma bateria executava"
########################################################################
check "container create cria SEM arrancar" ok bash -c "'$BIN' container create --name $T-cc $IMG sleep 300 >/dev/null && [ \"\$(stof $T-cc)\" = created ]"
check "container exists: 0 para um que existe" 0 "$BIN" container exists "$T-cc"
check "container exists: 1 e calado para um que não existe" ok bash -c "out=\$('$BIN' container exists nada-$T 2>&1); [ \$? -eq 1 ] && [ -z \"\$out\" ]"
check "container clone: parado, com o mesmo comando" ok bash -c "'$BIN' container clone --name $T-cl $T-cc >/dev/null && [ \"\$(stof $T-cl)\" = created ] && [ \"\$(_cj $T-cl command)\" = \"\$(_cj $T-cc command)\" ]"
check "container clone para um nome que existe recusa" fail "$BIN" container clone --name "$T-cc" "$T-cl"
quiet "$BIN" start "$T-cc"; quiet "$BIN" exec "$T-cc" sh -c 'echo marca > /marca'
check "container export -o leva o ficheiro escrito" ok bash -c "'$BIN' container export -o $W/exp.tar $T-cc && tar -tf $W/exp.tar | grep -qx marca"
check "container mount dá um caminho com o ficheiro" ok bash -c "p=\$('$BIN' container mount $T-cc) && [ -f \"\$p/marca\" ]"
check "container unmount" ok "$BIN" container unmount "$T-cc"
check "container umount (alias) é aceite" ok bash -c "'$BIN' container mount $T-cc >/dev/null && '$BIN' container umount $T-cc"
if command -v criu >/dev/null 2>&1; then
  skip "container checkpoint/restore sem CRIU dizem 69" "este host TEM criu"
else
  check "container checkpoint sem CRIU recusa com 69" 69 "$BIN" container checkpoint "$T-cc"
  check "container restore sem CRIU recusa com 69" 69 "$BIN" container restore "$T-cc"
fi
quiet "$BIN" rm -f "$T-cc" "$T-cl"

section "atalhos de topo == forma canónica"
quiet "$BIN" create --name "$T-al" "$IMG" sh -c 'echo um; echo dois'; quiet "$BIN" start "$T-al"; quiet "$BIN" wait "$T-al"
for pair in "ps -a -q|container ls -a -q" "logs $T-al|container logs $T-al" "port $T-al|container port $T-al" "images -q|image ls -q"; do
  a="${pair%%|*}"; b="${pair##*|}"
  check "'$a' == '$b'" ok bash -c "x=\$('$BIN' $a 2>&1; echo rc=\$?); y=\$('$BIN' $b 2>&1; echo rc=\$?); [ \"\$x\" = \"\$y\" ] || { echo \"TOPO: \$x\"; echo \"CANON: \$y\"; false; }"
done
xfail "inspect de topo existe (docker/podman)" parity-top-level-inspect ok "$BIN" inspect "$T-al"
quiet "$BIN" rm -f "$T-al"

section "image: as folhas canónicas"
check "image inspect é JSON" ok bash -c "'$BIN' image inspect $IMG | python3 -c 'import json,sys; json.load(sys.stdin)'"
check "image exists 0 / 1" ok bash -c "'$BIN' image exists $IMG && ! '$BIN' image exists naoexiste-$T:1"
check "image tree" ok "$BIN" image tree "$IMG"
quiet "$BIN" tag "$IMG" "local/$T:a"
check "image untag tira o nome e deixa a imagem" ok bash -c "'$BIN' image untag local/$T:a && ! '$BIN' image exists local/$T:a && '$BIN' image exists $IMG"
check "image diff consigo mesma: nada só de um lado" ok bash -c "[ \$('$BIN' image diff $IMG $IMG | grep -c '<none>') -eq 2 ]"
quiet "$BIN" create --name "$T-rf" "$IMG" true; quiet "$BIN" container export -o "$W/rootfs.tar" "$T-rf"; quiet "$BIN" rm -f "$T-rf"
check "image import cria uma imagem que corre" ok bash -c "'$BIN' image import $W/rootfs.tar local/$T-imp:1 >/dev/null && '$BIN' run --rm local/$T-imp:1 /bin/true"
printf 'FROM %s\nRUN echo construida > /c\n' "$IMG" >"$W/Dockerfile"
check "image build --tag constrói e corre" ok bash -c "'$BIN' image build --tag local/$T-b:1 $W >/dev/null && '$BIN' run --rm local/$T-b:1 cat /c | grep -qx construida"
check "image search (rede)" ok bash -c "'$BIN' image search --limit 3 busybox | grep -qi busybox"
# Era o achado semantics-provenance-class (DX-1000, rc 1); corrigido a 2026-12-11.
check "image provenance sem proveniência diz 'não existe' (4), não 'argumento inválido'" 4 "$BIN" image provenance "local/$T-b:1"
# Era o achado semantics-attestations-local; corrigido a 2026-12-11.
check "image attestations de uma imagem SÓ local não diz 'no such image' (diz que vivem num registo)" ok bash -c "out=\$('$BIN' image attestations local/$T-b:1 2>&1); ! grep -q 'no such image' <<<\"\$out\""
check "image sign sem --key recusa" fail "$BIN" image sign "local/$T-b:1"
check "image push para um registo que não responde falha" fail "$BIN" image push "local/$T-b:1" "127.0.0.1:1/x:1"
quiet "$BIN" rmi -f "local/$T-b:1" "local/$T-imp:1"

section "volume / network / bucket / builder: as folhas canónicas"
quiet "$BIN" volume create "$T-v"; quiet "$BIN" run --rm -v "$T-v:/d" "$IMG" sh -c 'echo dado > /d/f'
check "volume exists 0 / 1" ok bash -c "'$BIN' volume exists $T-v && ! '$BIN' volume exists nada-$T"
check "volume export -o leva o ficheiro" ok bash -c "'$BIN' volume export -o $W/v.tar $T-v && tar -tf $W/v.tar | grep -q 'f\$'"
quiet "$BIN" volume create "$T-v2"
check "volume import repõe o conteúdo noutro volume" ok bash -c "'$BIN' volume import $T-v2 $W/v.tar && '$BIN' run --rm -v $T-v2:/d $IMG cat /d/f | grep -qx dado"
check "volume import para um volume que não existe recusa" fail "$BIN" volume import "nada-$T" "$W/v.tar"
check "volume mount dá um caminho com o ficheiro" ok bash -c "p=\$('$BIN' volume mount $T-v) && [ -f \"\$p/f\" ]"
check "volume unmount" ok "$BIN" volume unmount "$T-v"
quiet "$BIN" volume rm "$T-v" "$T-v2"
quiet "$BIN" network create "$T-nr"
check "network exists 0 / 1" ok bash -c "'$BIN' network exists $T-nr && ! '$BIN' network exists nada-$T"
quiet "$BIN" run -d --name "$T-nrc" --network "$T-nr" "$IMG" sleep 300
IP1=$(ipof "$T-nrc")
check "network reload: o contentor fica ligado e com o mesmo IP" ok bash -c "'$BIN' network reload $T-nr && [ \"\$(ipof $T-nrc)\" = '$IP1' ] && '$BIN' exec $T-nrc ip -o -4 a | grep -q '$IP1'"
quiet "$BIN" rm -f "$T-nrc"
check "network prune -f tira a rede sem uso" ok bash -c "'$BIN' network prune -f >/dev/null && ! '$BIN' network exists $T-nr"
check "bucket ls" ok "$BIN" bucket ls
check "bucket inspect de um que não existe recusa" fail "$BIN" bucket inspect "nada-$T"
check "bucket rm de um que não existe recusa" fail "$BIN" bucket rm "nada-$T"
check "builder prune -f" ok "$BIN" builder prune -f

section "pod: o ciclo imperativo sobre um pod de manifesto"
cat >"$W/pod.yaml" <<YAML
apiVersion: compute.delonix.io/v1beta1
kind: Pod
metadata: { name: $T-pod }
spec:
  containers:
    - { name: a, image: $IMG, command: ["sh","-c","httpd -f -p 8080 -h /etc"] }
    - { name: b, image: $IMG, command: ["sleep","600"] }
YAML
check "pod create -f" ok "$BIN" pod create -f "$W/pod.yaml"
check "pod exists 0 / 1" ok bash -c "'$BIN' pod exists $T-pod && ! '$BIN' pod exists nada-$T"
check "pod ps lista-o" ok bash -c "'$BIN' pod ps | grep -q $T-pod"
check "pod inspect é JSON com os dois membros" ok bash -c "'$BIN' pod inspect $T-pod | python3 -c 'import json,sys; s=sys.stdin.read(); json.loads(s); assert \"$T-pod-a\" in s and \"$T-pod-b\" in s'"
check "pod: os membros partilham localhost" ok "$BIN" exec "$T-pod-b" wget -q -T3 -O /dev/null http://127.0.0.1:8080/hostname
check "pod top" ok "$BIN" pod top "$T-pod"
check "pod pause congela os dois" ok bash -c "'$BIN' pod pause $T-pod && [ \"\$(stof $T-pod-a)\" = paused ] && [ \"\$(stof $T-pod-b)\" = paused ]"
check "pod unpause" ok bash -c "'$BIN' pod unpause $T-pod && [ \"\$(stof $T-pod-a)\" = running ]"
check "pod kill -s TERM" ok "$BIN" pod kill -s TERM "$T-pod"
# o httpd como PID 1 não tem handler de TERM e fica vivo; o sleep morre, mas a
# política `always` dos membros volta a arrancá-lo — o `stop` deixa-o parado de
# certeza, que é o caso que se quer medir: um membro vivo e outro parado
quiet "$BIN" stop "$T-pod-b"
check "pod start com um membro vivo e outro parado arranca o parado (podman)" ok bash -c "[ \"\$(stof $T-pod-b)\" != running ] && '$BIN' pod start $T-pod && [ \"\$(stof $T-pod-a)\" = running ] && [ \"\$(stof $T-pod-b)\" = running ]"
check "pod activate de um pod parado arranca todos os membros, e repetir é sucesso (ADR-0150)" ok bash -c "'$BIN' pod stop $T-pod && '$BIN' pod activate $T-pod --timeout 30 && [ \"\$(stof $T-pod-a)\" = running ] && [ \"\$(stof $T-pod-b)\" = running ] && '$BIN' pod activate $T-pod --timeout 30"
check "pod restart" ok "$BIN" pod restart "$T-pod"
check "pod stop" ok bash -c "'$BIN' pod stop $T-pod && [ \"\$(stof $T-pod-b)\" != running ]"
check "pod prune tira o pod parado" ok bash -c "'$BIN' pod prune -f >/dev/null 2>&1 || '$BIN' pod prune >/dev/null; ! '$BIN' pod exists $T-pod"
quiet "$BIN" pod create -f "$W/pod.yaml"
check "pod rm tira o pod e os membros" ok bash -c "'$BIN' pod rm -f $T-pod && ! '$BIN' pod exists $T-pod && ! '$BIN' container exists $T-pod-a"

section "oci-runtime: um bundle real"
mkdir -p "$W/bundle/rootfs"; tar -C "$W/bundle/rootfs" -xf "$W/rootfs.tar" 2>/dev/null
python3 - "$W/bundle/config.json" <<'PY'
import json, os, sys
c = {"ociVersion": "1.0.2",
     "process": {"terminal": False, "user": {"uid": 0, "gid": 0}, "args": ["sleep", "120"],
                 "env": ["PATH=/bin:/usr/bin"], "cwd": "/"},
     "root": {"path": "rootfs", "readonly": True}, "hostname": "oci",
     "mounts": [{"destination": "/proc", "type": "proc", "source": "proc"}],
     "linux": {"namespaces": [{"type": t} for t in ("pid", "mount", "uts", "ipc", "user")],
               "uidMappings": [{"containerID": 0, "hostID": os.getuid(), "size": 1}],
               "gidMappings": [{"containerID": 0, "hostID": os.getgid(), "size": 1}]}}
json.dump(c, open(sys.argv[1], "w"))
PY
check "oci-runtime create" ok "$BIN" oci-runtime create --bundle "$W/bundle" "$T-oci"
check "oci-runtime state = created" ok bash -c "'$BIN' oci-runtime state $T-oci | grep -q '\"created\"'"
check "#1804: oci-runtime create of an id in use is refused (5)" 5 "$BIN" oci-runtime create --bundle "$W/bundle" "$T-oci"
check "#1804: oci-runtime create of an id with a slash is refused (1)" 1 "$BIN" oci-runtime create --bundle "$W/bundle" "../../$T-esc"
check "oci-runtime start" ok "$BIN" oci-runtime start "$T-oci"
check "oci-runtime state = running" ok bash -c "'$BIN' oci-runtime state $T-oci | grep -q '\"running\"'"
check "oci-runtime kill TERM" ok "$BIN" oci-runtime kill "$T-oci" TERM
check "oci-runtime delete" ok bash -c "sleep 1; '$BIN' oci-runtime delete --force $T-oci 2>/dev/null || '$BIN' oci-runtime delete $T-oci"
check "oci-runtime state depois do delete falha" fail "$BIN" oci-runtime state "$T-oci"

section "manifest convert / system support-bundle"
printf 'services:\n  web: { image: %s, command: ["sleep","60"], ports: ["127.0.0.1:18501:80"] }\n' "$IMG" >"$W/compose.yaml"
check "manifest convert de um compose" ok "$BIN" manifest convert -f "$W/compose.yaml"
check "system support-bundle -o escreve um arquivo" ok bash -c "'$BIN' system support-bundle -o $W/sb.tar.gz && [ -s $W/sb.tar.gz ]"
check "system support-bundle redige um segredo por omissão" ok bash -c "'$BIN' secret create $T-sb --from-literal K=SEGREDO-$T >/dev/null && '$BIN' system support-bundle -o $W/sb2.tar.gz >/dev/null && mkdir -p $W/sb2 && tar -C $W/sb2 -xzf $W/sb2.tar.gz && ! grep -rq SEGREDO-$T $W/sb2; r=\$?; '$BIN' secret rm $T-sb >/dev/null 2>&1; exit \$r"

########################################################################
section "vm image build: as ferramentas antes do download"
# Achado 8: sem libguestfs o build descarregava ~600 MB e só depois falhava com
# DX-1000. Um PATH com tudo MENOS o libguestfs, e uma raiz própria (vazia, logo
# sem a imagem base em cache): o build tem de recusar com rc 69 sem escrever
# um byte. Os dois caminhos: a receita golden e um VMfile.
mkdir -p "$W/nogfs" "$W/vmictx"
for d in $(echo "$PATH" | tr ':' ' '); do for f in "$d"/*; do b=${f##*/}
  case $b in virt-*|guestfish|libguestfs*|guestmount|guestunmount) continue;; esac
  [ -e "$W/nogfs/$b" ] || ln -s "$f" "$W/nogfs/$b" 2>/dev/null; done; done
printf 'FROM ubuntu:24.04\nRUN true\n' >"$W/vmictx/Vmfile"
for how in golden vmfile; do
  if [ $how = vmfile ]; then args="vm image build -f $W/vmictx/Vmfile -t local/$T-vmi:1 $W/vmictx"
  else args="vm image build --no-k8s -t local/$T-vmi:1"; fi
  check "vm image build ($how) sem libguestfs: rc 69 antes de descarregar" ok bash -c "
    rm -rf '$W/vmiroot'; DELONIX_ROOT='$W/vmiroot' PATH='$W/nogfs' timeout 60 '$BIN' $args >'$W/vmi.out' 2>&1; rc=\$?
    [ \$rc = 69 ] || { echo \"rc \$rc\"; tail -3 '$W/vmi.out'; exit 1; }
    n=\$(du -sb '$W/vmiroot' 2>/dev/null | cut -f1); [ \"\${n:-0}\" -lt 1048576 ] || { echo \"escreveu \$n bytes\"; exit 1; }"
done

########################################################################
section "frota: node-ca / serve node-enroll / node-enroll / node-api"
########################################################################
check "node-ca init (CN por omissão)" ok "$BIN" node-ca init --out-cert "$W/ca.pem" --out-key "$W/ca.key"
check "node-ca init recusa sobrescrever sem --force" fail "$BIN" node-ca init --out-cert "$W/ca.pem" --out-key "$W/ca.key"
check "a chave da CA é 0600" ok bash -c "[ \"\$(stat -c %a $W/ca.key)\" = 600 ]"
TOK="n1=$(head -c16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
printf '%s\n' "$TOK" >"$W/tok"; chmod 600 "$W/tok"
printf 'semidentidade\n' >"$W/tok-nu"; chmod 600 "$W/tok-nu"
check "serve node-enroll recusa um token sem identidade" fail "$BIN" serve node-enroll --addr tcp://127.0.0.1:18519 --ca-key "$W/ca.key" --ca-cert "$W/ca.pem" --token-file "$W/tok-nu"
"$BIN" serve node-enroll --addr tcp://127.0.0.1:18511 --ca-key "$W/ca.key" --ca-cert "$W/ca.pem" --token-file "$W/tok" >"$W/enroll.log" 2>&1 &
ENROLL_PID=$!; sleep 2
enr() { "$BIN" node-enroll --server 127.0.0.1:18511 --ca "$W/ca.pem" "$@"; }
check "node-enroll com um token errado recusa (401)" ok bash -c "out=\$('$BIN' node-enroll --server 127.0.0.1:18511 --ca $W/ca.pem --token n1=errado --cn n1 --out-key $W/x.key --out-cert $W/x.pem 2>&1); [ \$? -ne 0 ] && grep -q 401 <<<\"\$out\""
check "node-enroll recusa um --cn que não é a identidade do token (antes ignorava-o calado)" ok bash -c "out=\$('$BIN' node-enroll --server 127.0.0.1:18511 --ca $W/ca.pem --token n1=errado --cn admin --out-key $W/x.key --out-cert $W/x.pem 2>&1); [ \$? -ne 0 ] && grep -q 'does not match the identity the token enrolls' <<<\"\$out\""
check "node-enroll com o token certo emite cert com CN do token" ok bash -c "'$BIN' node-enroll --server 127.0.0.1:18511 --ca $W/ca.pem --token '$TOK' --cn n1 --out-key $W/n1.key --out-cert $W/n1.pem >/dev/null && openssl x509 -in $W/n1.pem -noout -subject | grep -q 'CN *= *n1' && [ \"\$(stat -c %a $W/n1.key)\" = 600 ]"
check "node-enroll: o token é de uso único" fail enr --token "$TOK" --cn n1 --out-key "$W/n2.key" --out-cert "$W/n2.pem" --force
SER=$(openssl x509 -in "$W/n1.pem" -noout -serial 2>/dev/null | cut -d= -f2)
check "node-ca revoke do serial emitido escreve uma CRL com ele" ok bash -c "'$BIN' node-ca revoke --serial '${SER:-00}' --ca-key $W/ca.key --out $W/crl.pem && openssl crl -in $W/crl.pem -noout -text | grep -qi '${SER:-zz}'"
kill "$ENROLL_PID" 2>/dev/null; wait "$ENROLL_PID" 2>/dev/null; ENROLL_PID=
for l in info health capacity providers; do
  check "node-api $l contra um servidor que não existe falha" fail "$BIN" node-api "$l" --server 127.0.0.1:1 --ca "$W/ca.pem" --client-cert "$W/n1.pem" --client-key "$W/n1.key"
done
# CA com CN próprio: o servidor lê o CN do --ca-cert (antes, sem --cn, emitia o seu cert com issuer CN=delonix-node-ca)
mkdir -p "$W/ca2"
quiet "$BIN" node-ca init --cn "ca-$T" --out-cert "$W/ca2/ca.pem" --out-key "$W/ca2/ca.key"
printf 'n1=%s\n' "$(head -c16 /dev/urandom | od -An -tx1 | tr -d ' \n')" >"$W/ca2/tok"; chmod 600 "$W/ca2/tok"
"$BIN" serve node-enroll --addr tcp://127.0.0.1:18512 --ca-key "$W/ca2/ca.key" --ca-cert "$W/ca2/ca.pem" --token-file "$W/ca2/tok" >"$W/ca2/enroll.log" 2>&1 &
ENROLL_PID=$!; sleep 2
check "enroll funciona com uma CA de CN próprio (node-ca init --cn)" ok \
  "$BIN" node-enroll --server 127.0.0.1:18512 --ca "$W/ca2/ca.pem" --token "$(cat "$W/ca2/tok")" --cn n1 --out-key "$W/ca2/n1.key" --out-cert "$W/ca2/n1.pem"
kill "$ENROLL_PID" 2>/dev/null; wait "$ENROLL_PID" 2>/dev/null; ENROLL_PID=

########################################################################
section "semântica contra docker/podman (medido com os três na mesma VM)"
########################################################################
check "run sem -i NÃO entrega o stdin ao contentor" ok bash -c "out=\$(echo nao-devia | '$BIN' run --rm $IMG cat 2>/dev/null); [ -z \"\$out\" ]"
check "run -i entrega o stdin" ok bash -c "[ \"\$(echo eco | '$BIN' run --rm -i $IMG cat 2>/dev/null)\" = eco ]"
check "rm -f de um contentor que não existe é 0 (docker/podman)" 0 "$BIN" rm -f "nada-$T"
check "volume rm -f de um volume que não existe é 0 (docker/podman)" 0 "$BIN" volume rm -f "nada-$T"
quiet "$BIN" run -d --name "$T-jae" "$IMG" sleep 300
check "start de um contentor já em execução é 0 (docker/podman)" 0 "$BIN" start "$T-jae"
quiet "$BIN" rm -f "$T-jae"
check "run IMG <não-executável> diz 126 (podman; docker documenta 126)" 126 "$BIN" run --rm "$IMG" /etc
check "run IMG <inexistente> diz 127" 127 "$BIN" run --rm "$IMG" /naoexiste
check "run IMG sh -c 'exit 7' propaga 7" 7 "$BIN" run --rm "$IMG" sh -c 'exit 7'
check "flag desconhecida antes da imagem é uso inválido (2), não 1" 2 "$BIN" run --naoexiste-flag "$IMG"
check "container inspect de um que não existe diz 4 como os outros 'não existe'" 4 "$BIN" container inspect "nada-$T"
check "rm de um que não existe diz 4" 4 "$BIN" rm "nada-$T"
xfail "-e VAR sem valor herda o valor do cliente" parity-env-passthrough ok bash -c "[ \"\$(HOME=/marca-$T '$BIN' run --rm -e HOME $IMG sh -c 'echo \$HOME' 2>/dev/null)\" = /marca-$T ]"
check "-w para uma dir que não existe cria-a (como o docker)" ok bash -c "[ \"\$('$BIN' run --rm -w /nao/existe $IMG pwd 2>/dev/null)\" = /nao/existe ]"
check "volume create repetido é idempotente (como o docker)" ok bash -c "'$BIN' volume create $T-vd >/dev/null && '$BIN' volume create $T-vd >/dev/null; r=\$?; '$BIN' volume rm $T-vd >/dev/null; exit \$r"
# A marca `parity-logs-tail` saiu a 2026-12-15, no commit que a corrigiu (#1502):
# o `--tail` exigia `--log-cri` porque o campo dizia precisar de «per-line
# timestamps to find the last N», o que é falso. Os dois checks a seguir cobrem
# os outros dois defeitos do mesmo flagset, apanhados ao consertar este.
check "logs --tail sem --log-cri funciona (docker/podman)" ok bash -c "'$BIN' run --name $T-lt $IMG sh -c 'echo 1; echo 2; echo 3' >/dev/null 2>&1; out=\$('$BIN' logs --tail 1 $T-lt 2>&1); r=\$?; '$BIN' rm -f $T-lt >/dev/null; [ \$r -eq 0 ] && [ \"\$out\" = 3 ]"
check "logs --since aceita uma duração, não só segundos Unix (docker/podman)" ok bash -c "'$BIN' run --name $T-ls --log-cri $IMG sh -c 'echo a; echo b' >/dev/null 2>&1; out=\$('$BIN' logs --since 10m $T-ls 2>&1); r=\$?; out=\$(echo \"\$out\" | tr '\\n' ' '); '$BIN' rm -f $T-ls >/dev/null; [ \$r -eq 0 ] && [ \"\$out\" = \"a b \" ]"
check "logs -t é o atalho de --timestamps (docker/podman)" ok bash -c "'$BIN' run --name $T-lt2 --log-cri $IMG sh -c 'echo so-uma' >/dev/null 2>&1; out=\$('$BIN' logs -t $T-lt2 2>&1); r=\$?; '$BIN' rm -f $T-lt2 >/dev/null; [ \$r -eq 0 ] && echo \"\$out\" | grep -qE '^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9:.]+Z so-uma$'"
xfail "ps aceita --filter e --format" parity-format-filter ok "$BIN" ps -a --filter "name=$T" --format '{{.Names}}'

########################################################################
section "rede / DNS"
########################################################################
quiet "$BIN" network create "$T-n1"; quiet "$BIN" network create "$T-n2"
quiet "$BIN" run -d --name "$T-x" --network "$T-n1" --network-alias "apelido-$T" "$IMG" sleep 600
quiet "$BIN" run -d --name "$T-y" --network "$T-n1" "$IMG" sleep 600
quiet "$BIN" run -d --name "$T-z" --network "$T-n2" "$IMG" sleep 600
ns() { "$BIN" exec "$1" nslookup -timeout=2 "$2" 2>&1; }
export -f ns
check "DNS: um par na mesma rede resolve pelo nome" ok bash -c "ns $T-y $T-x | grep -q 'Address: $(ipof "$T-x")'"
check "DNS: o alias resolve" ok bash -c "ns $T-y apelido-$T | grep -q 'Address: $(ipof "$T-x")'"
check "DNS: o nome externo resolve (forward)" ok bash -c "ns $T-y example.com | grep -qE 'Address: [0-9]'"
check "L3: n1 não alcança n2 pelo IP" fail "$BIN" exec "$T-y" ping -c1 -W2 "$(ipof "$T-z")"
# O índice do DNS guardava um só endereço por container e não sabia de redes: um
# cliente em n1 resolvia um container que só está em n2, num endereço que não
# alcança (security-dns-across-networks). Corrigido a 2026-12-10: só se resolve
# um par numa rede que os dois partilham.
check "DNS: n1 NÃO resolve um contentor que só está em n2" fail bash -c "ns $T-y $T-z | grep -q 'Address: $(ipof "$T-z")'"
# O systemd-resolved do hospedeiro responde SERVFAIL a nomes de um só rótulo, e o
# getaddrinfo lia isso como «tenta outra vez» (EAI_AGAIN). O delonix passou a
# traduzir esse SERVFAIL em NXDOMAIN, só para nomes sem ponto (2026-12-10).
check "DNS: um nome curto que não existe é NXDOMAIN, não SERVFAIL" ok bash -c "ns $T-y naoexiste-$T | grep -q NXDOMAIN"
check "connect a quente: ganha a interface e alcança n2" ok bash -c "'$BIN' network connect $T-n2 $T-y >/dev/null && '$BIN' exec $T-y ping -c1 -W2 $(ipof "$T-z") >/dev/null"
# Um container ligado a duas redes era resolvido, a partir da segunda, pelo
# endereço da primeira, que a segunda não alcança. Agora dá o endereço da rede
# partilhada (2026-12-10).
check "DNS: visto de n2, o par ligado a n2 resolve num endereço que se alcança" ok bash -c "a=\$(ns $T-z $T-y | sed -n '/^Name:/,\$p' | grep -oE 'Address: [0-9.]+' | head -1 | cut -d' ' -f2); [ -n \"\$a\" ] && '$BIN' exec $T-z ping -c1 -W2 \"\$a\" >/dev/null"
check "disconnect a quente: deixa de alcançar n2" ok bash -c "'$BIN' network disconnect $T-n2 $T-y >/dev/null && ! '$BIN' exec $T-y ping -c1 -W2 $(ipof "$T-z") >/dev/null"
# rename + uma consulta ao nome novo + restart deixava o DNS da rede MUDO por uns
# segundos (bug-dns-rename-restart): a bridge seguia o menor MAC das suas portas,
# a consulta ensinava ao cliente o MAC do veth novo, e o restart apagava-o. O
# DNS voltava quando a entrada ARP expirava, ao fim de 9 a 45 s. Medido 4 em 4
# sequências antes da correcção (2026-12-10). A bridge passou a ter o MAC fixo.
# Repete-se 12 vezes porque o silêncio só acontecia quando o veth novo tinha um
# MAC menor que o da bridge.
check "DNS da rede responde logo a seguir a cada rename + consulta + restart (12×)" ok bash -c "
  for k in \$(seq 1 12); do
    '$BIN' run -d --name $T-px\$k --network $T-n1 $IMG sleep 600 >/dev/null 2>&1
    '$BIN' rename $T-px\$k $T-py\$k >/dev/null 2>&1
    ns $T-y $T-py\$k >/dev/null
    '$BIN' restart $T-py\$k >/dev/null 2>&1
    ns $T-y $T-y | grep -qE 'Address: [0-9]' || exit 1
  done"
for k in $(seq 1 12); do quiet "$BIN" rm -f "$T-py$k" "$T-px$k"; done
# Logo a seguir a um rename, o nome novo dava SERVFAIL e o velho ainda resolvia:
# o servidor DNS servia o índice construído antes do rename durante 2 s. Medido
# 9 e 10 em 10 voltas antes da correcção (2026-12-10). O índice passou a ser
# refeito quando a pasta dos containers muda.
check "DNS: logo a seguir a cada rename, o nome novo resolve e o velho não (8×)" ok bash -c "
  '$BIN' run -d --name $T-rn0 --network $T-n1 $IMG sleep 600 >/dev/null 2>&1
  for k in \$(seq 1 8); do
    ns $T-y $T-rn\$((k-1)) >/dev/null
    '$BIN' rename $T-rn\$((k-1)) $T-rn\$k >/dev/null 2>&1
    ns $T-y $T-rn\$k | grep -qE 'Address: [0-9]' || exit 1
    ! ns $T-y $T-rn\$((k-1)) | grep -qE 'Address: [0-9]' || exit 1
  done"
quiet "$BIN" rm -f "$T-rn8"
# O evento die levava o nome que o container tinha ao arrancar.
check "events: o die de um container renomeado a correr leva o nome novo" ok bash -c "
  '$BIN' run -d --name $T-dv $IMG sleep 3 >/dev/null 2>&1 &&
  '$BIN' rename $T-dv $T-dn >/dev/null 2>&1 && sleep 6 &&
  grep '\"action\":\"die\"' '$DELONIX_ROOT/events.jsonl' | grep -q '\"name\":\"$T-dn\"'"
quiet "$BIN" rm -f "$T-dn"
quiet "$BIN" net netns down
check "net netns down/up repõe o DNS" ok bash -c "'$BIN' net netns up >/dev/null 2>&1; '$BIN' start $T-x $T-y >/dev/null 2>&1; ns $T-y $T-x | grep -qE 'Address: [0-9]'"
check "IPAM: sub-rede sobreposta recusada com 5" 5 bash -c "'$BIN' network create --subnet 10.250.7.0/24 $T-n3 >/dev/null; '$BIN' network create --subnet 10.250.7.128/25 $T-n4"
check "IPAM: IP fixo dentro da sub-rede" ok bash -c "'$BIN' run --rm --network $T-n3 --ip 10.250.7.50 $IMG ip -o -4 a | grep -q 10.250.7.50"
check "IPAM: a mensagem de IP fora da sub-rede escreve a sub-rede bem" ok bash -c "out=\$('$BIN' run --rm --network $T-n3 --ip 10.9.9.9 $IMG true 2>&1); grep -qF '(10.250.7.0/24)' <<<\"\$out\" && ! grep -q '/24\\.0\\.0/16' <<<\"\$out\""
check "IPAM: --ip com o gateway diz que é o gateway, não que não pertence" ok bash -c "out=\$('$BIN' run --rm --network $T-n3 --ip 10.250.7.1 $IMG true 2>&1); grep -q 'is the gateway of network' <<<\"\$out\" && ! grep -q 'does not belong' <<<\"\$out\""
check "porta publicada responde em 127.0.0.1" ok bash -c "'$BIN' run -d --name $T-s1 -p 127.0.0.1:18481:8080 $IMG sh -c 'mkdir -p /w; echo ola > /w/i; httpd -f -p 8080 -h /w' >/dev/null && sleep 2 && curl -s -m5 http://127.0.0.1:18481/i | grep -qx ola"
check "porta já publicada por outro é recusada" fail "$BIN" run -d --name "$T-s2" -p 127.0.0.1:18481:8080 "$IMG" sleep 60
xfail "-p HOST::CTR (porta aleatória) é aceite" parity-random-port ok "$BIN" run --rm -p 127.0.0.1::80 "$IMG" true

########################################################################
section "segurança"
########################################################################
quiet "$BIN" run -d --name "$T-cp" "$IMG" sh -c 'ln -s / /raiz; mkdir -p /d; sleep 300'; sleep 1
mkdir -p "$W/alvo"; echo isco >"$W/isco"
check "cp para dentro por um symlink '/' do contentor fica no rootfs" ok bash -c "'$BIN' cp $W/isco $T-cp:/raiz$W/alvo/via-symlink >/dev/null 2>&1; [ ! -e $W/alvo/via-symlink ]"
check "cp para dentro com ../ fica no rootfs" ok bash -c "'$BIN' cp $W/isco $T-cp:/../../../../$W/alvo/dotdot >/dev/null 2>&1; [ ! -e $W/alvo/dotdot ]"
check "cp para fora por /raiz/etc/shadow lê o do CONTENTOR" ok bash -c "'$BIN' cp $T-cp:/raiz/etc/shadow $W/sh.out && [ \"\$(md5sum < $W/sh.out | cut -d' ' -f1)\" = \"\$('$BIN' exec $T-cp cat /etc/shadow | md5sum | cut -d' ' -f1)\" ]"
quiet "$BIN" rm -f "$T-cp"
python3 - "$W" <<'PY'
import hashlib, io, json, sys, tarfile
w = sys.argv[1]
lb = io.BytesIO()
with tarfile.open(fileobj=lb, mode="w") as t:
    for name in ("../../../../" + w.lstrip("/") + "/slip-rel", "/" + w.lstrip("/") + "/slip-abs"):
        d = b"slip\n"; i = tarfile.TarInfo(name); i.size = len(d); t.addfile(i, io.BytesIO(d))
layer = lb.getvalue(); open(w + "/rootfs-maligno.tar", "wb").write(layer)
dig = hashlib.sha256(layer).hexdigest()
cfg = json.dumps({"architecture": "amd64", "os": "linux", "rootfs": {"type": "layers", "diff_ids": ["sha256:" + dig]}, "config": {}}).encode()
cd = hashlib.sha256(cfg).hexdigest()
ob = io.BytesIO()
with tarfile.open(fileobj=ob, mode="w") as t:
    for n, d in ((dig + "/layer.tar", layer), (cd + ".json", cfg),
                 ("manifest.json", json.dumps([{"Config": cd + ".json", "RepoTags": ["maligna:1"], "Layers": [dig + "/layer.tar"]}]).encode())):
        i = tarfile.TarInfo(n); i.size = len(d); t.addfile(i, io.BytesIO(d))
open(w + "/imagem-maligna.tar", "wb").write(ob.getvalue())
PY
quiet "$BIN" load -i "$W/imagem-maligna.tar"
check "run de uma imagem com ../ na camada recusa a extracção" fail "$BIN" run --rm maligna:1 /bin/true
check "nada da camada maligna saiu para o host (load+run)" ok bash -c "! ls $W | grep -q '^slip'"
xfail "load recusa logo um arquivo com entradas ../ (não só no run)" semantics-load-validates-late fail "$BIN" load -i "$W/imagem-maligna.tar"
quiet "$BIN" image import "$W/rootfs-maligno.tar" maligna-imp:1
check "import + create de rootfs com ../ não escreve no host" ok bash -c "'$BIN' create --name $T-imp maligna-imp:1 /x >/dev/null 2>&1; '$BIN' rm -f $T-imp >/dev/null 2>&1; ! ls $W | grep -q '^slip'"
mkdir -p "$W/ctx"
printf 'FROM %s\nCOPY ../isco /isco\n' "$IMG" >"$W/ctx/Dockerfile"
check "build: COPY ../ recusado" fail "$BIN" build -t "$T-b1" "$W/ctx"
ln -sf "$W/isco" "$W/ctx/lnk"; printf 'FROM %s\nCOPY lnk /lnk\n' "$IMG" >"$W/ctx/Dockerfile"
check "build: COPY de um symlink para fora do contexto recusado" fail "$BIN" build -t "$T-b2" "$W/ctx"
printf 'FROM %s\nCOPY /etc/shadow /s\n' "$IMG" >"$W/ctx/Dockerfile"
check "build: COPY de um caminho absoluto do host recusado" fail "$BIN" build -t "$T-b3" "$W/ctx"
mkdir -p "$W/srv"; echo "SEGREDO-LOOPBACK-$T" >"$W/srv/index.html"
( cd "$W/srv" && exec python3 -m http.server 18600 --bind 127.0.0.1 ) >/dev/null 2>&1 &
HTTPD_PID=$!; sleep 1
printf 'FROM %s\nRUN wget -q -T3 -O- http://127.0.0.1:18600/ || echo NAO-ALCANCOU\n' "$IMG" >"$W/ctx/Dockerfile"
check "run (omissão) NÃO alcança um serviço em 127.0.0.1 do host" ok bash -c "! '$BIN' run --rm $IMG wget -q -T3 -O- http://127.0.0.1:18600/ 2>/dev/null | grep -q SEGREDO"
check "build --network none NÃO alcança o loopback do host" ok bash -c "! '$BIN' build --no-cache --network none -t $T-b4 $W/ctx 2>&1 | grep -q SEGREDO-LOOPBACK"
# The three modes on the same Dockerfile. The RUN always succeeds (`|| echo`),
# so each check reads which of the two markers the build printed: a build that
# failed for another reason prints neither and fails the check.
check "build (omissão) NÃO alcança um serviço em 127.0.0.1 do host" ok bash -c "o=\$('$BIN' build --no-cache -t $T-b5 $W/ctx 2>&1) && grep -q NAO-ALCANCOU <<<\"\$o\" && ! grep -q SEGREDO-LOOPBACK <<<\"\$o\""
check "build --network host alcança-o (a sonda distingue os modos)" ok bash -c "'$BIN' build --no-cache --network host -t $T-b6 $W/ctx 2>&1 | grep -q SEGREDO-LOOPBACK"
printf 'FROM %s\nRUN nslookup -timeout=3 example.com\n' "$IMG" >"$W/ctx/Dockerfile"
check "build (omissão) continua com saída: o RUN resolve um nome de fora" ok "$BIN" build --no-cache -t "$T-b7" "$W/ctx"
kill "$HTTPD_PID" 2>/dev/null; HTTPD_PID=
for b in b1 b2 b3 b4 b5 b6 b7; do quiet "$BIN" rmi "$T-$b"; done
check "predefinição: NoNewPrivs=1 e Seccomp=2" ok bash -c "s=\$('$BIN' run --rm $IMG cat /proc/self/status); grep -q '^NoNewPrivs:.1' <<<\"\$s\" && grep -q '^Seccomp:.2' <<<\"\$s\""
check "predefinição: sem CAP_MKNOD (mknod EPERM)" fail "$BIN" run --rm "$IMG" mknod /tmp/sda b 8 0
check "predefinição: /proc/sys só de leitura" fail "$BIN" run --rm "$IMG" sh -c 'echo 1 > /proc/sys/kernel/sysrq'
check "predefinição: o contentor não vê os processos do host" ok bash -c "[ \$('$BIN' run --rm $IMG sh -c 'ls /proc | grep -c \"^[0-9]\"') -lt 10 ]"
# O /proc/sysrq-trigger é mascarado com /dev/null em todo o contentor (mais forte do que
# só de leitura); o inspect listava-o em readonly_paths. Agora lista-o onde se aplica.
check "/proc/sysrq-trigger: mascarado a /dev/null, e o inspect diz mascarado (não só de leitura)" ok bash -c "
  '$BIN' run -d --name $T-sq $IMG sleep 60 >/dev/null 2>&1 &&
  '$BIN' exec $T-sq sh -c '[ -c /proc/sysrq-trigger ] && echo h > /proc/sysrq-trigger' &&
  '$BIN' container inspect $T-sq | python3 -c 'import json,sys
d=json.load(sys.stdin); d=d[0] if isinstance(d,list) else d
p=\"/proc/sysrq-trigger\"
sys.exit(0 if p in (d.get(\"masked_paths\") or []) and p not in (d.get(\"readonly_paths\") or []) else 1)'"
quiet "$BIN" rm -f "$T-sq"
check "nomes com ../ recusados: container, volume, network" ok bash -c "! '$BIN' create --name '../$T' $IMG true 2>/dev/null && ! '$BIN' volume create '../$T' 2>/dev/null && ! '$BIN' network create '../$T' 2>/dev/null"
check "manifesto com metadata.name ../ recusado pelo apply" fail bash -c "printf 'apiVersion: delonix.io/v1\nkind: Container\nmetadata: { name: \"../../$T\" }\nspec: { image: $IMG, command: [\"true\"] }\n' > $W/mf.yaml; '$BIN' apply -f $W/mf.yaml"
check "plan recusa o mesmo nome que o apply recusa" fail "$BIN" plan -f "$W/mf.yaml"
check "socket da API de gestão é 0600" ok bash -c "'$BIN' serve api --addr unix://$W/api.sock >/dev/null 2>&1 & p=\$!; sleep 2; m=\$(stat -c %a $W/api.sock 2>/dev/null); kill \$p 2>/dev/null; [ \"\$m\" = 600 ]"

########################################################################
section "carga e concorrência"
########################################################################
for i in $(seq 1 10); do ( "$BIN" run -d --name "$T-mesmo" "$IMG" sleep 120 >/dev/null 2>&1; echo $? ) & done >"$W/rcs"; wait
check "10 runs com o mesmo nome: exactamente 1 ganha" ok bash -c "[ \$(grep -cx 0 $W/rcs) -eq 1 ] && [ \$(names -a | grep -cx $T-mesmo) -eq 1 ]"
check "... e os 9 que perdem dizem conflito (5)" ok bash -c "[ \$(grep -cx 5 $W/rcs) -eq 9 ]"
quiet "$BIN" rm -f "$T-mesmo"
N="${E2E_GRUPOS_N:-30}"
quiet "$BIN" network create "$T-cg"
for i in $(seq 1 "$N"); do ( "$BIN" run -d --name "$T-c$i" --network "$T-cg" "$IMG" sleep 600 >/dev/null 2>&1; echo $? ) & done >"$W/prc"; wait
check "$N runs paralelos na mesma rede: todos rc 0" ok bash -c "[ \$(grep -cx 0 $W/prc) -eq $N ]"
check "... e com IPs todos distintos e não vazios" ok bash -c "for i in \$(seq 1 $N); do ipof $T-c\$i; done > $W/ips; [ \$(grep -c . $W/ips) -eq $N ] && [ -z \"\$(sort $W/ips | uniq -d)\" ]"
check "... e cada um resolve o par pelo nome" ok bash -c "for i in \$(seq 2 $N); do '$BIN' exec $T-c\$i nslookup -timeout=2 $T-c\$((i-1)) >/dev/null 2>&1 || exit 1; done"
check "50 exec paralelos sem falhas" ok bash -c "for i in \$(seq 1 50); do ( '$BIN' exec $T-c1 true >/dev/null 2>&1 || echo F ) & done > $W/ex; wait; ! grep -q F $W/ex"
for i in $(seq 1 "$N"); do ( "$BIN" rm -f "$T-c$i" >/dev/null 2>&1; echo $? ) & done >"$W/rmrc"; wait
check "$N rm paralelos: todos rc 0 e nenhum resto" ok bash -c "[ \$(grep -cx 0 $W/rmrc) -eq $N ] && [ \$(names -a | grep -c '^$T-c') -eq 0 ]"
check "a rede sai depois dos rm" ok "$BIN" network rm "$T-cg"
for i in $(seq 1 10); do ( "$BIN" network create "$T-pn$i" >/dev/null 2>&1; echo $? ) & done >"$W/nrc"; wait
check "10 network create paralelos: sub-redes distintas" ok bash -c "[ \$(grep -cx 0 $W/nrc) -eq 10 ] && for i in \$(seq 1 10); do netfield $T-pn\$i subnet; done | sort | uniq -d | grep -q . && exit 1 || exit 0"
for i in $(seq 1 10); do quiet "$BIN" network rm "$T-pn$i"; done
quiet "$BIN" volume create "$T-cv"
for i in 1 2 3 4; do ( "$BIN" run --rm -v "$T-cv:/d" "$IMG" sh -c "for j in \$(seq 1 200); do echo $i-\$j >> /d/f; done" >/dev/null 2>&1 ) & done; wait
check "4 escritores concorrentes num volume: 800 linhas" ok bash -c "[ \"\$('$BIN' run --rm -v $T-cv:/d $IMG sh -c 'wc -l < /d/f' | tr -d ' ')\" = 800 ]"
quiet "$BIN" volume rm "$T-cv"
quiet "$BIN" run --name "$T-log" "$IMG" sh -c 'i=0; while [ $i -lt 200000 ]; do echo "linha-$i"; i=$((i+1)); done'
check "logs mostra o que está retido no disco (log + log.1), não só o ficheiro activo" ok bash -c "lp=\$(_cj $T-log log_path); retido=\$(cat \"\$lp\" \"\$lp\".* 2>/dev/null | grep -c '^linha-'); visto=\$('$BIN' logs $T-log 2>/dev/null | grep -c '^linha-'); echo retido=\$retido visto=\$visto; [ \"\$visto\" -eq \"\$retido\" ]"
quiet "$BIN" rm -f "$T-log"

########################################################################
echo
echo "=== RESUMO ==="
echo "PASS=$PASS FAIL=$FAIL XFAIL=$XFAIL XPASS=$XPASS SKIP=$SKIP"
((${#FAILED[@]})) && { echo "FAIL:"; printf '  - %s\n' "${FAILED[@]}"; }
((${#XPASSED[@]})) && { echo "XPASS (tirar a marca):"; printf '  - %s\n' "${XPASSED[@]}"; }
((${#XFAILED[@]})) && { echo "XFAIL (defeito com achado):"; printf '  - %s\n' "${XFAILED[@]}"; }
((${#SKIPPED[@]})) && { echo "SKIP:"; printf '  - %s\n' "${SKIPPED[@]}"; }
(( FAIL > 0 || XPASS > 0 )) && exit 1
exit 0
