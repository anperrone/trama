#!/bin/sh
# Cargo invokes this wrapper for workspace crates only. Keep dependencies cacheable.
exec "$@" -C instrument-coverage
