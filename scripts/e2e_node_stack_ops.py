#!/usr/bin/env python3
"""E2E scenarios for StackService (PlanStack, ApplyStack, DestroyStack), against
a running `delonix serve node-api`: a stack never reaches what another one
applied (ADR-0106 D7).

Called by scripts/e2e.sh, one scenario per check:

    BIN=<delonix> NODESOCK=<socket> DELONIX_ROOT=<root> \
        e2e_node_stack_ops.py <scenario>

Only volumes, so no image and no network is needed.
"""

import base64
import os
import sys
import tempfile

from e2e_node_network_ops import call, cli, ok

VOLUMES = os.path.join(os.environ["DELONIX_ROOT"], "volumes")


def manifest(*names, stack=None):
    # `Delete`, or a prune would keep the volume and prove nothing.
    docs = [
        "apiVersion: storage.delonix.io/v1alpha1\nkind: Volume\n"
        f"metadata: {{ name: {n} }}\nspec: {{ reclaimPolicy: Delete }}\n"
        for n in names
    ]
    if stack:
        docs.append(
            "apiVersion: core.delonix.io/v1alpha1\nkind: Stack\n"
            f"metadata: {{ name: {stack} }}\nspec: {{}}\n"
        )
    return "---\n".join(docs)


def stack(verb, name, text, **extra):
    body = {"manifest": base64.b64encode(text.encode()).decode(), **extra}
    return call("POST", f"/v1/stacks/{name}:{verb}", body)


def done(answer, what):
    code, _, op = answer
    ok(code == 200 and op["state"] == "OPERATION_STATE_SUCCEEDED", (what, code, op))


def data(volume):
    return os.path.join(VOLUMES, volume, "_data", "f")


def write(volume):
    with open(data(volume), "w") as f:
        f.write(volume)


def shared(*names):
    """What the node API applied before it passed the stack's name."""
    with tempfile.TemporaryDirectory() as d:
        path = os.path.join(d, "m.yaml")
        with open(path, "w") as f:
            f.write(manifest(*names))
        rc, out = cli("stack", "apply", "-f", path, "--name", "manifests")
        ok(rc == 0, out)
    for n in names:
        write(n)


def cleanup(*names):
    for n in names:
        cli("volume", "rm", n)


def scenario_prune():
    """`prune` removes what this stack no longer declares, and nothing else."""
    done(stack("apply", "e2st-a", manifest("e2st-a1")), "apply a")
    write("e2st-a1")
    done(stack("apply", "e2st-b", manifest("e2st-b1", "e2st-b2")), "apply b")
    write("e2st-b1")
    only = manifest("e2st-b1")
    code, _, plan = stack("plan", "e2st-b", only, prune=True)
    changed = {
        c["target"]: c["action"]
        for c in plan["changes"]
        if c["action"] != "CHANGE_ACTION_NO_OP"
    }
    ok(changed == {"Volume/e2st-b2": "CHANGE_ACTION_DELETE"}, plan)
    done(stack("apply", "e2st-b", only, prune=True), "prune b")
    ok(os.path.exists(data("e2st-a1")), "prune of b removed a's data")
    ok(os.path.exists(data("e2st-b1")), "prune of b removed what b declares")
    ok(not os.path.exists(os.path.join(VOLUMES, "e2st-b2")), "b2 was not pruned")
    # A name another stack holds is a conflict, never a second owner.
    code, _, plan = stack("plan", "e2st-b", manifest("e2st-a1"))
    ok(plan["changes"][0]["action"] == "CHANGE_ACTION_CONFLICT", plan)
    ok(plan["changes"][0]["reason"], plan)
    code, _, op = stack("apply", "e2st-b", manifest("e2st-a1"))
    ok(op["state"] == "OPERATION_STATE_FAILED", op)
    done(stack("destroy", "e2st-b", only), "destroy b")
    ok(os.path.exists(data("e2st-a1")), "destroy of b removed a's data")
    ok(not os.path.exists(data("e2st-b1")), "destroy of b left b1")
    cleanup("e2st-a1")


def scenario_takeover():
    """What an older node API applied goes to the stack that names it."""
    shared("e2st-x", "e2st-y", "e2st-z")
    code, _, plan = stack("plan", "e2st-new", manifest("e2st-x"), prune=True)
    got = [(c["target"], c["action"]) for c in plan["changes"]]
    ok(got == [("Volume/e2st-x", "CHANGE_ACTION_ADOPT")], plan)
    done(stack("apply", "e2st-new", manifest("e2st-x"), prune=True), "take over")
    for n in ("e2st-x", "e2st-y", "e2st-z"):
        ok(os.path.exists(data(n)), f"the take-over lost {n}")
    code, _, plan = stack("plan", "e2st-new", manifest("e2st-x"), prune=True)
    ok(not plan.get("has_changes"), plan)
    code, _, plan = stack("plan", "e2st-other", manifest("e2st-x"))
    ok(plan["changes"][0]["action"] == "CHANGE_ACTION_CONFLICT", plan)
    # A destroy reaches the shared ones its manifest names, and only those.
    done(stack("destroy", "e2st-old", manifest("e2st-y")), "destroy a shared one")
    ok(not os.path.exists(data("e2st-y")), "e2st-y was left behind")
    ok(os.path.exists(data("e2st-x")), "the destroy removed e2st-new's")
    ok(os.path.exists(data("e2st-z")), "the destroy removed an unnamed one")
    cleanup("e2st-x", "e2st-z")


def scenario_refused():
    """A name that cannot be trusted is 400, before anything is written."""
    text = manifest("e2st-never")
    for verb in ("plan", "apply", "destroy"):
        for name, body in (
            ("manifests", text),
            ("gitops.default.web", text),
            ("-x", text),
            ("e2st-a", manifest("e2st-never", stack="e2st-b")),
        ):
            code, _, doc = stack(verb, name, body)
            ok(code == 400, (verb, name, code, doc))
    ok(not os.path.exists(os.path.join(VOLUMES, "e2st-never")), "it was created")
    same = manifest("e2st-same", stack="e2st-a")
    done(stack("apply", "e2st-a", same), "the same name twice")
    done(stack("destroy", "e2st-a", same), "destroy")


if __name__ == "__main__":
    globals()["scenario_" + sys.argv[1]]()
