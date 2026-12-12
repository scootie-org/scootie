# Lockfiles

A lockfile pins every layer to a commit, so a build is reproducible and a layer
bump is a reviewable diff.

`kas lock` writes the lockfile next to the first config file on the command
line, and a build of that config picks it up automatically.

```sh
# from the workdir (~/scootie), inside the container:
./kas-src/kas-container lock sources/meta-scootie/kas/mdb.yml   # -> kas/mdb.yml.lock
./kas-src/kas-container lock sources/meta-scootie/kas/dbc.yml   # -> kas/dbc.yml.lock

# a build of the same config then uses the pins:
./kas-src/kas-container build sources/meta-scootie/kas/mdb.yml
```

`*.yml.lock` files are not generated yet, though `kas/scootie.yml` already pins
8 of 9 external repos directly by `commit:` (only `meta-mender` and the
`rpi4.yml` repos remain on branches). Lockfiles will be written once a channel
is cut. The pre-5.5 `kas/lock/<channel>-<target>.yml` naming and `kas dump --lock`
workflow are no longer needed now that kas 5.5 provides the dedicated `lock` subcommand.

`meta-scootie` itself has no `url:`, so kas cannot pin it to a commit; a release
pins the layer by publishing the whole repository at a tag.
