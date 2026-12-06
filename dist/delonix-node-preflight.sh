#!/bin/sh
# delonix-node-preflight — verifica, num nó, os pré-requisitos de rede de um
# perfil de CNI. Instalado pela imagem dourada em /usr/local/bin e corrido pelo
# `delonix cluster apply`/`cluster kubeadm` ANTES do `kubeadm init`/`join`.
#
# PORQUE EXISTE. A golden passou a persistir módulos e sysctls (ver
# `k8s_recipes::cni_prereq_recipes`), mas há pré-requisitos que ela
# deliberadamente NÃO configura — o bpffs e a hierarquia unificada de cgroup já
# são verdade por omissão nestas distribuições, e escrever por cima de um
# sistema que funciona para satisfazer uma checklist é a maneira de partir o que
# não era preciso tocar. O que não se configura, verifica-se: uma verificação
# que falha alto vale mais do que uma alteração que não fez nada em silêncio.
#
# CONTRATO. Primeiro argumento: o nome do perfil
# (cilium|calico|flannel|default|none). Segundo, OPCIONAL: o papel do nó
# (control-plane|worker), que decide quais portas se verificam. Sem ele as
# portas são SKIP e dizem porquê — um argumento a mais não pode fazer um nó
# preparado por uma versão antiga deste motor passar a falhar por uso
# incorrecto.
# Imprime uma linha por verificação e sai com:
#   0  tudo o que este perfil precisa está presente
#   1  falta algo que este perfil precisa (as linhas FAIL dizem o quê)
#   2  uso incorrecto
# NUNCA sai 0 por não ter conseguido verificar: um «não sei» conta como falha,
# porque um preflight que se cala quando não consegue medir é pior do que
# nenhum.
#
# Reporta TODAS as falhas, não para na primeira — a mesma razão do
# `scripts/lab_preflight.sh` deste repositório: um nó a que falta uma coisa é a
# mesma mentira um nível acima quando só se nomeia a primeira.

set -u

PROFILE="${1:-}"
case "$PROFILE" in
    cilium | calico | flannel | default | none) ;;
    *)
        echo "uso: $0 <cilium|calico|flannel|default|none> [control-plane|worker]" >&2
        exit 2
        ;;
esac

ROLE="${2:-}"
case "$ROLE" in
    control-plane | worker | "") ;;
    *)
        echo "uso: $0 <cilium|calico|flannel|default|none> [control-plane|worker]" >&2
        exit 2
        ;;
esac

fails=0

ok()   { echo "OK    $1"; }
fail() { echo "FAIL  $1"; fails=$((fails + 1)); }
skip() { echo "SKIP  $1"; }

# --- comum a qualquer nó kubeadm -------------------------------------------

if [ "$(id -u)" -ne 0 ]; then
    # Sem root não se lê /proc/sys com fiabilidade nem se vê o cgroup todo. Dizer
    # «não sei» e sair 1, nunca passar por omissão.
    fail "este preflight precisa de root para medir (correu como uid $(id -u))"
    echo "$fails verificação(ões) falhada(s)"
    exit 1
fi

if swapon --show 2>/dev/null | grep -q .; then
    fail "swap activa — o kubelet recusa arrancar com swap (ver a receita 'swap desligado')"
else
    ok "swap desligada agora"
fi

# A persistência, que é meia verificação separada da de cima: a doc do
# Kubernetes nomeia TRÊS sítios — «/etc/fstab, systemd.swap, or as configured on
# the system» — e medir só a swap viva dá um nó que passa, trabalha, reinicia e
# não volta, porque o kubelet recusa arrancar com swap.
if [ "$(readlink /etc/systemd/system/swap.target 2>/dev/null)" = /dev/null ]; then
    ok "swap.target mascarado (nada a liga no arranque)"
else
    fail "swap.target NÃO está mascarado — uma unit *.swap, um zram-generator ou um swapfile activado por outra via volta no próximo arranque e o kubelet não arranca"
fi
# E as units de swap que o systemd conhece AGORA, que é o que a auditoria pediu
# que se lesse: o fstab é só uma das origens delas.
swap_units="$(systemctl list-units --type=swap --no-legend --all 2>/dev/null |
    awk '$1 != "" && $0 !~ /not-found/ {print $1}' | tr '\n' ' ')"
if [ -n "${swap_units% }" ]; then
    skip "units de swap conhecidas pelo systemd: ${swap_units% }(mascarar o swap.target impede-as de arrancar; a lista fica para diagnóstico)"
else
    skip "nenhuma unit de swap conhecida pelo systemd"
fi

for m in overlay br_netfilter; do
    if lsmod 2>/dev/null | grep -q "^$m" || [ -d "/sys/module/$m" ]; then
        ok "módulo $m presente"
    else
        fail "módulo $m ausente — o kubelet e o CNI precisam dele"
    fi
done

# Os TRÊS que a receita escreve. Faltava o ip6tables: a receita persistia-o e
# nada o media, pelo que um nó em que ele não ficasse a 1 passava.
for s in net.ipv4.ip_forward net.bridge.bridge-nf-call-iptables \
    net.bridge.bridge-nf-call-ip6tables; do
    v="$(sysctl -n "$s" 2>/dev/null || echo "")"
    if [ "$v" = "1" ]; then
        ok "$s=1"
    elif [ -z "$v" ] && [ "$s" = net.bridge.bridge-nf-call-ip6tables ] &&
        [ ! -d /proc/sys/net/ipv6 ]; then
        # Um kernel sem IPv6 não tem esta chave, e exigi-la seria recusar um nó
        # que está bem para IPv4. A chave ausente COM IPv6 presente continua a
        # ser falha: aí o br_netfilter não a registou.
        skip "$s ausente num kernel sem IPv6"
    else
        fail "$s=${v:-ausente} (tem de ser 1)"
    fi
done

# A ÚNICA coisa que o CRI deste motor exige e que mais ninguém verifica: o
# socket a que o kubeadm vai falar. Um nó sem ele falha no preflight do kubeadm
# com uma mensagem sobre containerd, que manda o leitor para o lado errado.
if systemctl is-active --quiet delonix-cri 2>/dev/null; then
    ok "delonix-cri activo"
else
    fail "delonix-cri não está activo — o kubeadm não tem CRI a que falar"
fi
if [ -S /run/delonix-cri.sock ]; then
    ok "socket /run/delonix-cri.sock presente"
else
    fail "socket /run/delonix-cri.sock ausente"
fi

# --- portas -----------------------------------------------------------------
# A doc lista as portas que o kubeadm exige livres, e dá o teste
# (`nc 127.0.0.1 6443 -zv -w 2`). Nada aqui olhava para elas.
#
# A pergunta certa NÃO é «esta porta está livre». Num segundo `cluster apply`
# contra um plano de controlo que já está de pé, a 6443 está ocupada — pelo
# apiserver, legitimamente — e um preflight que exigisse portas livres
# reprovaria todo o re-apply de um cluster vivo. A pergunta é «está ocupada por
# algo que não é do Kubernetes», que é a condição em que o preflight do kubeadm
# recusa o nó.
#
# A gama de NodePort (30000-32767) NÃO é varrida de propósito: são 2768 portas,
# estão livres por omissão, e varrê-las trocaria uma verificação útil por 2768
# linhas de ruído.
K8S_OWN="kube-apiserver etcd kubelet kube-scheduler kube-controller-manager kube-proxy delonix-cri delonix"

# DUAS perguntas, e separá-las foi uma correcção a esta própria verificação,
# encontrada a medi-la em vez de a ler. «Há alguém em escuta?» e «quem?» não
# são a mesma pergunta: quem consegue ver o socket mas não ler o processo dono
# obtém nome VAZIO, e a primeira versão disto leu nome vazio como «porta
# livre». Medido num namespace de utilizador a 2026-12-05: a porta 6443 estava
# ocupada, o `ss` imprimiu a linha, o nome saiu vazio, e a verificação dizia
# «livre» — o silêncio outra vez a ler-se como sucesso. Um «não sei» conta como
# falha, como o cabeçalho deste script promete.
port_listener() { ss -ltnH "sport = :$1" 2>/dev/null | grep -q .; }
port_occupant() {
    ss -ltnHp "sport = :$1" 2>/dev/null |
        sed -n 's/.*users:((\"\([^\"]*\)\".*/\1/p' | head -1
}

case "$ROLE" in
    control-plane) need_ports="6443 2379 2380 10250 10257 10259" ;;
    worker) need_ports="10250 10256" ;;
    *) need_ports="" ;;
esac
if [ -z "$ROLE" ]; then
    skip "portas (o papel do nó não foi dado; corre com um segundo argumento control-plane|worker)"
fi
for prt in $need_ports; do
    if ! port_listener "$prt"; then
        ok "porta $prt livre"
        continue
    fi
    occ="$(port_occupant "$prt")"
    if [ -z "$occ" ]; then
        fail "porta $prt ocupada por um processo que não consegui identificar — o preflight do kubeadm recusa o nó"
    elif printf '%s\n' $K8S_OWN | grep -qx "$occ"; then
        ok "porta $prt ocupada pelo próprio $occ"
    else
        fail "porta $prt ocupada por '$occ', que não é um componente do Kubernetes — o preflight do kubeadm recusa o nó"
    fi
done

# --- plugins CNI de referência ---------------------------------------------
# Quais, depende do perfil: um binário em falta que o perfil nunca executa não
# é motivo para recusar o nó.
case "$PROFILE" in
    cilium)  need_plugins="loopback portmap" ;;
    calico)  need_plugins="loopback portmap bandwidth" ;;
    flannel) need_plugins="loopback bridge host-local portmap" ;;
    default) need_plugins="loopback bridge host-local portmap" ;;
    none)    need_plugins="" ;;
esac
for p in $need_plugins; do
    if [ -x "/opt/cni/bin/$p" ]; then
        ok "plugin /opt/cni/bin/$p"
    else
        fail "plugin /opt/cni/bin/$p ausente — a cadeia deste perfil executa-o"
    fi
done

# --- encapsulamento ---------------------------------------------------------
# Sem o módulo, a interface de túnel não nasce e o tráfego entre nós não sai do
# nó — a falha lê-se como «pods do mesmo nó falam, de nós diferentes não».
case "$PROFILE" in
    cilium | calico | flannel)
        if modprobe -n vxlan 2>/dev/null || [ -d /sys/module/vxlan ]; then
            ok "vxlan disponível"
        else
            fail "vxlan indisponível — sem ele não há tráfego de pods entre nós"
        fi
        ;;
    *) skip "encapsulamento (o perfil $PROFILE não encapsula)" ;;
esac

# --- específico do Cilium ---------------------------------------------------
if [ "$PROFILE" = "cilium" ]; then
    # bpffs: o agente guarda aqui os mapas eBPF. O systemd monta-o por omissão
    # nestas distribuições — é precisamente por isso que a golden NÃO o escreve
    # e que se verifica aqui.
    if mount 2>/dev/null | grep -q "on /sys/fs/bpf type bpf"; then
        ok "bpffs montado em /sys/fs/bpf"
    else
        fail "/sys/fs/bpf não está montado como bpf — o agente Cilium não consegue fixar os mapas eBPF"
    fi
    # cgroup v2 unificado: o Cilium liga programas eBPF ao cgroup root.
    if [ -f /sys/fs/cgroup/cgroup.controllers ]; then
        ok "cgroup v2 (hierarquia unificada)"
    else
        fail "cgroup v2 unificado ausente — o Cilium liga programas eBPF ao cgroup root"
    fi
    # O kernel. 5.10 é o mínimo que a documentação do Cilium declara; abaixo
    # disso o dataplane dele não arranca.
    kv="$(uname -r)"
    kmaj="${kv%%.*}"
    krest="${kv#*.}"
    kmin="${krest%%.*}"
    if [ "${kmaj:-0}" -gt 5 ] 2>/dev/null ||
        { [ "${kmaj:-0}" -eq 5 ] 2>/dev/null && [ "${kmin:-0}" -ge 10 ] 2>/dev/null; }; then
        ok "kernel $kv (>= 5.10)"
    else
        fail "kernel $kv é anterior a 5.10, o mínimo do dataplane eBPF do Cilium"
    fi
fi

# --- específico do Calico ---------------------------------------------------
if [ "$PROFILE" = "calico" ]; then
    # O calico-node recusa arrancar com rp_filter=1 nas interfaces dos pods.
    v="$(sysctl -n net.ipv4.conf.all.rp_filter 2>/dev/null || echo "")"
    if [ "$v" = "0" ] || [ "$v" = "2" ]; then
        ok "net.ipv4.conf.all.rp_filter=$v"
    else
        fail "net.ipv4.conf.all.rp_filter=${v:-ausente} — o calico-node recusa arrancar com 1"
    fi
    for m in ip_tables nf_conntrack; do
        if lsmod 2>/dev/null | grep -q "^$m" || [ -d "/sys/module/$m" ]; then
            ok "módulo $m presente"
        else
            fail "módulo $m ausente — o Calico programa iptables directamente"
        fi
    done
fi

# --- diagnóstico ------------------------------------------------------------
# Não falha o nó: é o que permite DIAGNOSTICAR, não o que faz a rede funcionar.
# O `crictl` sem configuração aponta para os sockets padrão e não para o deste
# motor, pelo que todo o diagnóstico ao nível do CRI num nó delonix exige
# `-r unix:///run/delonix-cri.sock` à mão — por quem, na maior parte dos casos,
# conhece Kubernetes e não conhece delonix. Não impede nada de funcionar, logo
# não reprova o nó.
if [ -f /etc/crictl.yaml ] && grep -q 'delonix-cri.sock' /etc/crictl.yaml 2>/dev/null; then
    ok "/etc/crictl.yaml aponta para o CRI deste motor"
else
    skip "/etc/crictl.yaml não aponta para /run/delonix-cri.sock (o crictl precisa de -r à mão; não impede a rede)"
fi

# --- identidade do nó -------------------------------------------------------
# «Unique hostname, MAC address, and product_uuid for every node.» · «Kubernetes
# uses these values to uniquely identify the nodes in the cluster. If these
# values are not unique to each node, the installation process may fail.»
#
# Um nó NÃO pode decidir isto sozinho: unicidade é uma propriedade do conjunto.
# Por isso estas linhas não reprovam nada — imprimem o que o motor compara
# entre máquinas (ver `cluster::check_distinct_node_identities`), e deixam a
# prova no ecrã de quem está a ler o preflight.
#
# Só interfaces com dispositivo por trás (`/sys/class/net/*/device`): a
# loopback, as bridges, as dummy e as veth não têm, e os MACs delas são ou
# zeros ou aleatórios por arranque — compará-los daria falsos duplicados e
# falsos distintos.
echo "IDENT hostname=$(hostname 2>/dev/null)"
for i in /sys/class/net/*; do
    [ -e "$i/device" ] || continue
    echo "IDENT mac=$(cat "$i/address" 2>/dev/null) dev=$(basename "$i")"
done
echo "IDENT product_uuid=$(cat /sys/class/dmi/id/product_uuid 2>/dev/null)"

for t in ip ss tcpdump ethtool conntrack; do
    if command -v "$t" >/dev/null 2>&1; then
        ok "ferramenta de diagnóstico $t"
    else
        skip "ferramenta de diagnóstico $t ausente (não impede a rede; dificulta o diagnóstico)"
    fi
done

if [ "$fails" -eq 0 ]; then
    echo "preflight do perfil $PROFILE: tudo presente"
    exit 0
fi
echo "preflight do perfil $PROFILE: $fails verificação(ões) falhada(s)"
exit 1
