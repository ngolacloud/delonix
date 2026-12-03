# WordPress __TEMPLATE_VERSION__: the PRODUCTION image of this project — the
# official wordpress image (pinned by `-v`, like every template's base) with
# your own themes and plugins from wp-content/ baked in:
#
#   docker build -t __NAME__:prod .
#
# Development does not use it: compose.yaml runs the same official image and
# mounts your wp-content/ directories into it, so a PHP edit needs no rebuild.
# WordPress still needs MariaDB to install: run this image where a database is
# (WORDPRESS_DB_* through the environment, as in compose.yaml), never alone.
FROM wordpress:__TEMPLATE_VERSION__
# Your code lands BESIDE WordPress's own, never replacing it: the base image
# keeps core and the bundled themes/plugins, and these are copied on top.
COPY wp-content/plugins/ /var/www/html/wp-content/plugins/
COPY wp-content/themes/ /var/www/html/wp-content/themes/
# health: WordPress serves /wp-login.php (compose.yaml probes it).
