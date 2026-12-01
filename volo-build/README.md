<picture>
  <source media="(prefers-color-scheme: light)" srcset="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-light.png?sanitize=true" />
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-dark.png?sanitize=true" />
  <img alt="Volo" src="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-light.png?sanitize=true" />
</picture>

volo-build compiles thrift and protobuf idl files into rust code at compile-time.

## Example

Usually, if you are using `volo-cli` to generate the code, you don't need to use `volo-build` directly.

If you want to use `volo-build` directly, you can follow the following steps:

First, add `volo-build` to your `Cargo.toml`:

```toml
[build-dependencies]
volo-build = "*" # make sure you use a compatible version with `volo`
```

Second, creates a `build.rs` file:

```rust,ignore
fn main() {
    volo_build::ConfigBuilder::default().write().unwrap();
}
```

Third, creates a `volo.yml` file in the same directory of `build.rs` with the following layout:

```yaml
entries:
  default:
    filename: volo_gen.rs
    protocol: thrift
    repos:
      volo:
        url: git@github.com:cloudwego/volo.git
        ref: main
        lock: <commit hash>
    services:
      - idl:
          source: local
          path: path/to/your/idl.thrift
      - idl:
          source: git
          repo: volo
          path: path/in/repo/idl.thrift
  proto:
    filename: volo_gen_proto.rs
    protocol: protobuf
    services:
      - idl:
          source: local
          path: path/to/your/protobuf/idl.proto
          includes:
            - path/to/your/protobuf/
```

Each entry generates one file for one protocol. `volo idl add` and `volo repo add` from `volo-cli`
maintain this file for you, including the locked commit of each git repository.

That's it!
