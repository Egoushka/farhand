# Upgrading farhand

Each [GitHub release](https://github.com/Egoushka/farhand/releases) lists what changed. Anything that needs action from you (a renamed option, a changed default, a removed command) is under an **Upgrading** heading in that release's notes. The notes are generated from commit titles: a title with `!` after the type (`feat!:`) or a `BREAKING CHANGE:` footer is a breaking change and always gets that heading.

Versions follow [semantic versioning](https://semver.org): a patch (`x.y.Z`) is a fix, a minor (`x.Y.0`) adds something and keeps working, a major (`X.0.0`) may need changes on your side.

To check what you have: `farhand --version`. If something stops working after an upgrade, run the diagnostics and [open a bug](https://github.com/Egoushka/farhand/issues/new?template=bug.yml).
