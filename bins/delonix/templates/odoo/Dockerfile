# Odoo __TEMPLATE_VERSION__: the PRODUCTION image of this project — the official
# odoo image (pinned by `-v`, like every template's base) with your addons and
# the production config baked in, nothing bind-mounted:
#
#   docker build -t __NAME__:prod .
#
# Development does not use it: compose.yaml runs the same official image and
# bind-mounts addons/ and config/, so a Python/XML edit lands on the next
# restart with no rebuild. Odoo still needs PostgreSQL to boot: run this image
# where a database is (DB host and password through the environment, as in
# compose.yaml), never alone.
FROM odoo:__TEMPLATE_VERSION__
# Your custom modules land here — Odoo scans /mnt/extra-addons on startup.
COPY addons /mnt/extra-addons
# The production config. Its two siblings — config/odoo-staging.conf and
# config/odoo-dev.conf — are NOT baked in: they are mounted by hand over this
# path in compose.yaml, which is why only this one is COPY-ed.
COPY config/odoo.conf /etc/odoo/odoo.conf
# The image's own user, stated: Delonix applies an image's USER only when
# asked (ADR-0062), so a runtime that honours it gets `odoo`, never root.
USER odoo
# health: Odoo's built-in /web/health (compose.yaml probes it).
