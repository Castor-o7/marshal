# Contributing (Castor fork)

## Merging a pull request

The usual way: once the watchman has verified the pull request at its head and every check is green there,
merge it with GitHub's button (`gh pr merge <N> --merge --match-head-commit <head>`), then record the merge
in Rally (`rally merge <STORY> --commit <merge>`).

If main has moved and the pull request conflicts with it, merge main into the branch, push, send the watchman
the new head and wait for their read of it before merging.

### Proposed trial, not yet in force: merging locally when only the roadmap conflicts (MAR-135)

**Not in force until the operator agrees**; the watchman has asked. Until this line says otherwise, merge
every pull request the usual way above, even one whose only conflict is the roadmap.

Every pull request appends its entry at the end of `docs/roadmap.md`, so any two collide there.
`.gitattributes` makes the roadmap merge as a union, which keeps both entries, but GitHub's merge button
ignores that (tested on #154/#155). As a trial, on Castor-o7/marshal only, the watchman proposes merging
such a pull request locally. The terms, once in force:

1. **Only** for a pull request that is verified at its head, green at that head, and whose **only**
   conflict with main is `docs/roadmap.md`. Anything else that conflicts goes the usual way above.
2. On an up-to-date main, with nothing of your own on it:

   ```bash
   git fetch castor && git checkout --detach castor/main
   before=$(git rev-parse HEAD)
   git merge --no-ff --no-edit <verified head>
   python3 scripts/local_merge_check.py "$before" <verified head>
   ```

   The merge must stop on nothing (the roadmap merges as a union). The check must say the merge is the
   pull request's diff and nothing else.
3. Push it as main (`git push castor HEAD:main`). GitHub marks the pull request merged when its head reaches
   main. If the push is refused because main moved, start again from step 2.
4. Record the merge in Rally (`rally merge <STORY> --commit <merge>`) and send the watchman the merge
   commit. They read it against the verified head, as for any merge.

The operator may end the trial. If so, `.gitattributes` and the roadmap check stay, and merges go back to
the button.

## The roadmap

Each story's entry is once in `docs/roadmap.md`: `scripts/ci/test_roadmap.py`, run by the `check` job,
fails when a story id heads two entries. That's what a union merge does to an entry two branches both
edited.
