# VMfile — syntax highlighting for Delonix

Colours a `VMfile`, the recipe
[Delonix](https://github.com/ngolacloud/delonix) builds a bootable VM image
from:

```
delonix vm image build -t myapp:latest .
```

Recognised on `VMfile`, `VMfile.*`, `*.VMfile` and `*.vmfile`.

What the grammar marks, and nothing beyond it:

* `FROM <image> [AS <stage>]`, with the image highlighted apart — it is the one
  argument that names something outside the file;
* the instructions `cmd/vmfile.rs` accepts: `RUN`, `COPY`, `ENV`, `USER`,
  `PASSWORD`, `ROOTPASSWORD`, `CLOUDINIT`, `SSHKEY`, `SIZE`, `HOSTNAME`,
  `VCPUS`, `MEMORY`, `HYPERVISOR`, `LABEL`. The engine's parser fails closed on
  anything else, so this list is not allowed to grow past it;
* `--from=<stage>`, trailing-backslash continuations, quoted strings;
* comments — only a WHOLE line, exactly as the parser reads them, so
  `RUN sed -i 's/#a/b/'` keeps its hash.

Highlighting only: no language server, no commands, no activation code, nothing
that runs. `delonix` itself is not needed to use it.

## Install

```
curl -fsSL https://github.com/ngolacloud/delonix/releases/latest/download/install-vscode.sh | bash
```

That script serves VS Code and its forks through one CLI, and verifies the
`.vsix` against the release's signed `SHA256SUMS` before installing. By hand:

```
code --install-extension delonix-vscode.vsix
```

The asset is built from this folder inside the engine's own release job, so it
lands in the same signature as every other asset.

## Licence

Apache-2.0 — see `LICENSE`.
