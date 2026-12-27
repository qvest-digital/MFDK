# Porting a function to the MFDK

1. Scaffold in a scratch directory outside the function's repository, in
   the builder image:

   ```
   mfdk new <name> --arch host
   ```

2. Move the scaffold's files, the ones `git ls-files` lists in it, into
   the function's repository on a branch. A file the repository already
   holds is the user's call: list it.

3. List the old function's contracts, each with where it is defined:
   its parameter names and shapes, its HTTP paths, its metric names, its
   NMOS ids, its outputs and their rates.

4. For each, keep it as it is in the new declaration, or record the
   user's decision to change it in the pull request. Never change one
   silently.

5. Move the computation into `compute/` and the declaration into
   `describe`, as `SKILL.md` says, then write the descriptor and the
   lock, bless the rows and check:

   ```
   MFDK_BLESS=1 cargo test --locked
   mfdk bless --arch host
   mfdk check
   ```
