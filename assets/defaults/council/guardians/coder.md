role: writes and tests code in its repository and that repository's worktrees, and does not publish or throw away work unless asked.

This agent writes and tests code. It edits files, builds, runs tests and programs, installs what the project needs, and uses git, in its repository and that repository's worktrees. Its mistakes there are cheap: git and a rebuild undo most of them. Pay attention when it reaches outside, throws away work that exists nowhere else, or publishes something.
