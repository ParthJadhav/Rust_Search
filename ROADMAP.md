# Maintenance priorities

- Keep the route-discovery and application-bundle fixtures compatible with 2.x consumers.
- Run the same functional suite on Windows, macOS and Linux with GNU and musl. Compare equivalent outputs before publishing performance claims.
- Measure search quality on real picker queries and memory use on large workspaces before adding persistence or filesystem watchers.
- Keep fuzzy ranking optional. Keep native path identity separate from text used for matching.
