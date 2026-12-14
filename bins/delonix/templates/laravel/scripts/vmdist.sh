#!/bin/sh
# Assembles `vmdist/`: what the VM image is built from (see artifacts/VMfile).
#
# The image needs the application and the lock, and nothing else: `vendor/` is
# resolved inside the guest (composer's autoloader records absolute paths), and
# the tests, the dev tooling, `.env` and the SQLite database must never reach a
# disk image. `delonix vm image build` has no context filter, so this is what
# does the filtering.
set -eu
cd "$(dirname "$0")/.."

rm -rf vmdist
mkdir -p vmdist
cp -R app artisan bootstrap config database public routes composer.json vmdist/

if [ -f composer.lock ]; then
  cp composer.lock vmdist/
else
  echo "vmdist: composer.lock not found — the image will resolve dependencies at build time; run 'composer install' and commit composer.lock" >&2
fi

# The trees Laravel writes to at runtime. They are in the repository as empty
# directories with a .gitignore in each, and `cp -R` carries whatever a local
# run left in them, so they are emptied and recreated here.
rm -rf vmdist/storage vmdist/bootstrap/cache
mkdir -p vmdist/storage/framework/cache \
         vmdist/storage/framework/sessions \
         vmdist/storage/framework/views \
         vmdist/storage/app/private \
         vmdist/storage/logs \
         vmdist/bootstrap/cache

echo "vmdist: ready ($(find vmdist -type f | wc -l) files)"
