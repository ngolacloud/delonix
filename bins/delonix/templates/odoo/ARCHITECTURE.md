# Architecture

An Odoo __TEMPLATE_VERSION__ deployment plus the addons you write. Odoo **is**
the framework: the architecture this project owns is the boundary between
`addons/` and everything the upstream image already provides, and the two
configurations that decide how the server runs.

```
    ┌─────────── the image (odoo:__TEMPLATE_VERSION__, upstream) ────────────┐
    │ ORM · transactions · workflow · web client · reports · std addons     │
    └──────────────────────────────┬────────────────────────────────────────┘
                                   │ addons_path = /mnt/extra-addons
                                   ▼
  HTTP :__PORT__ ──►  /mnt/extra-addons  ◄──── addons/<module>/   ← your code
                                   │
                  ┌────────────────┴────────────────┐
                  ▼                                 ▼
            PostgreSQL (db service)      config/odoo.conf         (prod: baked
                                         config/odoo-staging.conf   in; the two
                                         config/odoo-dev.conf       others are
                                                                    mounted)
```

## What this project is today

`addons/` ships empty on purpose: the template is a **deployment**, not a
business domain. The two decisions it does make:

- **`config/odoo.conf`** — production, `COPY`-ed into the image by the
  `Dockerfile`. `list_db = False` (no web database manager), `proxy_mode`,
  `without_demo`, `workers = 2` and the per-worker ceilings. `db_name` /
  `dbfilter` pin the deployment to one database.
- **`config/odoo-staging.conf`** — the production shape with demo data allowed.
  It exists because the alternative — staging on the dev config — cannot
  reproduce the bugs staging is for: `dev_mode = all` forces `workers = 0`, and
  with no workers there is no cron and no bus, so scheduled actions and
  websocket notifications never run.
- **`config/odoo-dev.conf`** — development, with `dev_mode = all` and therefore
  `workers = 0`: autoreload has no second process to restart.

To use either, mount it in place of `config/odoo.conf` in `compose.yaml`'s
`volumes:` — the line is there with a comment saying so.

The stack comes up from `compose.yaml` alone; see [README.md](README.md).
`addons/` is `COPY`-ed into the image and also bind-mounted by `compose.yaml`,
so an edit under `addons/` is live while the image stays the unit of release.

## Dependency rules (enforced by `.pylintrc-mandatory`, run by pre-commit)

These are not style preferences: each one is a check that **blocks the commit**.

- **One directory per module under `addons/`**, each with its own
  `__manifest__.py`. `oca-checks-odoo-module` and `manifest-required-key`
  refuse a module whose manifest is missing a required key; `license-allowed`
  restricts `license` to the AGPL/GPL/LGPL set; `missing-readme` requires the
  module to document itself.
- **`version` in `__manifest__.py` belongs to this series.** `.pylintrc` and
  `.pylintrc-mandatory` pin `valid-odoo-versions=__TEMPLATE_VERSION__` and
  `manifest-version-format` refuses any other — a module from another series
  does not load, and the gate says so before the server does.
- **A module reaches another module's code through `depends`, never through a
  relative import.** `odoo-addons-relative-import` refuses
  `from ..other_addon import x`: the ORM loads addons in `depends` order, so a
  relative import works on your machine and breaks on a fresh database.
- **Business rules live in `models/`, not in `controllers/`.** A controller is
  one transport; a model method is reachable from the ORM, from a cron, from
  XML-RPC and from a test. `sql-injection` and `invalid-commit` both police
  the model layer, where the data actually is.
- **Never patch a standard addon in place.** Extend it — `_inherit` on the
  model, an XPath on the view, a new field in your own module.
  `dangerous-view-replace-wo-priority` and `dangerous-qweb-replace-wo-priority`
  refuse the replace that silently wins over someone else's.

Proof the gate works: write `addons/x/__manifest__.py` containing
`{"name": "x", "version": "1.0", "license": "AGPL-3"}` and run
`pre-commit run --all-files` — it fails naming `manifest-version-format`,
because the version must start with `__TEMPLATE_VERSION__.`.

## Extending: a first module

1. `addons/notes/__manifest__.py` — `name`, `version`
   `__TEMPLATE_VERSION__.1.0.0`, `license`, `author`, `depends: ["base"]`, `data`.
2. `addons/notes/__init__.py` + `addons/notes/models/` — the model and its
   rules; both `__init__.py` files import downwards.
3. `addons/notes/security/ir.model.access.csv` — access rights, listed in
   `data`. A model with no access rule is invisible to every non-superuser.
4. `addons/notes/views/note_views.xml` — the views, also listed in `data`.
5. `addons/notes/README.rst` — `missing-readme` requires it.
6. `addons/notes/tests/test_note.py` — these need a live database, so they run
   against the container, not in the lint job: see [README.md](README.md),
   «Tests and CI».
7. `pre-commit run --all-files` before the commit.

## Why not more

No service layer, no repository, no DI container. The ORM already **is** the
persistence boundary and the transaction scope; a layer over it buys a second
place to look and nothing else. The moment a rule has to run outside Odoo, that
is not a new folder — it is Path 3 in [README.md](README.md), a separate
service with its own deployment.
