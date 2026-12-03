# NAS-VM on the SDN via Cloud Hypervisor (100% rootless, no libvirt)

Boot a VM on the delonix SDN network (no firmware, no AppArmor, no
qemu:///system), with an IP discoverable via the SDN's DHCP and reachable by
any container on the same network.

> The original run of this recipe used an Ubuntu 22.04 cloud image with a `-kvm`
> kernel (`5.15.0-1101-kvm`, virtio built in). The steps below use a published
> base image instead; the kernel and initrd file names depend on the image, so
> read them from `./boot` after step 1.

## 0. Get a base image (once)
    delonix vm image pull ghcr.io/angolardevops/delonix-vm-base:ubuntu-24.04 --name base
    # the qcow2 lands in the VM image store: ~/.local/share/delonix/vm-images/base.qcow2
    # (rootless default state root; `delonix vm image describe base` shows the image)

## 1. Extract kernel+initrd from the image (once; no download)
    export LIBGUESTFS_BACKEND=direct
    virt-get-kernel -a ~/.local/share/delonix/vm-images/base.qcow2 -o ./boot
    # → boot/vmlinuz-<version>  and  boot/initrd.img-<version>

## 2. Boot on the SDN (direct kernel boot — no firmware needed)
    delonix vm create nasvm \
      --disk base \
      --memory 1G --vcpus 2 \
      --backend cloud-hypervisor --network pnet \
      --kernel ./boot/vmlinuz-<version> \
      --initrd ./boot/initrd.img-<version> \
      --cmdline "console=ttyS0 root=/dev/vda1 rw" \
      --hostname nasvm --ssh-key @$HOME/.ssh/id_ed25519.pub

    # With the EDK2 firmware (`CLOUDHV.fd`, installed by `install.sh`) the same
    # image also boots under Cloud Hypervisor without --kernel/--initrd/--cmdline.

    delonix describe vm nasvm    # Running, ip: 10.219.x.x (SDN's DHCP)

## 3. Reach the VM (from any container on the same network)
    delonix container run --net pnet -d --name probe alpine sleep 300
    delonix container exec probe ping -c2 <vm-ip>     # 0% loss
    delonix container exec probe nc -zv <vm-ip> 22     # open

## Notes
- A `-kvm` kernel (as in the original 22.04 run) has virtio built in → `root=/dev/vda1` with no
  external modules; with a generic kernel, the initrd carries the virtio modules.
- `root=/dev/vda1` assumes the root filesystem is the first partition; check with
  `virt-filesystems -a <qcow2>` if the image differs.
- `--backend libvirt` would give a NON-SDN VM (libvirt's own network); the SDN is the native path.
- For the HOST to consume a service from the VM (e.g. SMB/NFS), publish it through the ingress (DNAT) — same as a
  container; L3 inside the SDN is already proven.

## 4. SMB storage e2e — VM serves samba, container consumes it (PROVEN)

VM provisioned with samba via cloud-init (`--user-data <file>`, the SDN's egress does the apt install):

    [global]
      map to guest = Bad User
      security = user
    [delonixnas]
      path = /srv/nas
      guest ok = yes
      read only = no
      force user = root

Since `mount -t cifs` runs in the HOST's netns, the VM's SMB port is published to the host through the
ingress and mounted via `127.0.0.1`:

    delonix net netns publish nasvm 4445:445 --ip <vm-ip>       # DNAT host:4445 → VM:445
    sudo -E delonix volume create nastest \                     # mount needs CAP_SYS_ADMIN
      --driver cifs --opt server=127.0.0.1 --opt share=delonixnas \
      --opt options=port=4445,guest,vers=3.0
    sudo -E delonix container run -v nastest:/nas alpine \
      sh -c 'cat /nas/hello.txt; echo new > /nas/from-container.txt'
      # READS the file created inside the VM AND writes back — persisted on the VM's share.

Flow: `VM(samba, SDN) --smb--> ingress:4445 --cifs--> Storage vol --bind--> container`.
Teardown frees everything (unpublish + volume rm unmounts; `--disk`/data stay): container rm,
volume rm, netns unpublish, vm rm.
