<picture>
  <source media="(prefers-color-scheme: light)" srcset="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-light.png?sanitize=true" />
  <source media="(prefers-color-scheme: dark)" srcset="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-dark.png?sanitize=true" />
  <img alt="Volo" src="https://github.com/cloudwego/volo/raw/main/.github/assets/volo-light.png?sanitize=true" />
</picture>

`volo-cli` is the command line tool for Volo.

`volo-cli` provides the ability to generate default project layout and manage the idls used.

## Install

Simply run:

```bash
$ cargo install volo-cli
```

## Usage

```text
Usage: volo [OPTIONS] <COMMAND>

Commands:
  init     init your thrift or grpc project
  repo     manage your repo
  idl      manage your idl
  migrate  migrate your config from old version
  http     manage your http project
  help     Print this message or the help of the given subcommand(s)

Options:
  -v, --verbose...               Turn on the verbose mode.
  -n, --entry-name <ENTRY_NAME>  The entry name, defaults to 'default'. [default: default]
  -h, --help                     Print help
  -V, --version                  Print version
```

For more detailed examples, you can check the documentation (TODO).
