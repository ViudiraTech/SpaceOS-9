# The base system package

`base` groups the software that SpaceOS-9 needs to start and run. The desktop release already includes it. To add everyday apps and themes, see the [software guide](../../docs/SOFTWARE.md).

The minimal image built by `make image` installs the full `base-core` package. The desktop image uses `spk-runtime` to satisfy the same dependency while keeping the runtime provided by the desktop image.
