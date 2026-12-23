# Brand icons

Each variant has one source, `icon.svg`. Every other file in the folder is generated:

- `prod/`: released builds
- `nightly/`: nightly builds
- `dev/`: local development, also copied to `apps/web/public`

After changing a source, run `vp run icons:export`. `vp run icons:check` verifies the generated files without writing.

The mark inside the app is `apps/web/src/components/OceanMark.tsx`. Keep its path the same as the one in `icon.svg`.
