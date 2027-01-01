Added

- `honk-core config validate` parses and admits a dae source tree without starting the runtime, prints the effective `runtime` facts as one JSON object, and exits non-zero on a rejected configuration.
- honk-core publishes the `core-ready-<token>` marker the OpenWrt service script uses to confirm that a managed instance loaded the configuration it validated.
