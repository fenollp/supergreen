Write final containerfile to given path. Its directory must exist and the path be writable: this is checked on startup.

Helps e.g. create a containerfile of e.g. a binary to use for best caching of dependencies.

It is written once `cargo` is done, and builds what the packages worked on built (eg. all the binaries `cargo green install` installs, not their library): its final stage holds all of them, in the natural order of their names, case aside (eg. `bin2` before `bin10`). A build where every crate was fresh leaves it as it was.

*Use by setting this environment variable (no `Cargo.toml` setting):*
```shell
export CARGOGREEN_FINAL_PATH="$PWD/my-bin@1.0.0.Dockerfile"
```

