TypeScript formatting is now checked with `oxfmt` instead of Prettier, and
`effigy check` also reports dead code with `knip`. Indexed reads are checked
under `noUncheckedIndexedAccess`, so a missing array or match element is handled
rather than assumed.
