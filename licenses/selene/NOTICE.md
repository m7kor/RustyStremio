# Selene theme palettes and profile avatars

Theme palette definitions and profile avatars in RustyStremio are sourced from
[mattxslv/Selene](https://github.com/mattxslv/Selene) (MIT License, Copyright (c) 2026 Matthew Silva).

- Palette metadata: `theme/Palettes/palettes.json` (theme colors based on Omarchy and open palettes; see `THIRD-PARTY-NOTICES.md`).
- Profile avatars: a hand-picked subset of `theme/Avatars/*.jpg` (see the Avatars section of `THIRD-PARTY-NOTICES.md` for the upstream rights notice).
- The original Selene LICENSE and THIRD-PARTY-NOTICES.md are included in this folder.

RustyStremio bundles the avatars as a user-selectable profile picture gallery. If a rights
holder requests removal, remove the corresponding files from `app/assets/profile-avatars/`.


RustyStremio stores compact 256px copies of the curated source gamer pictures
in `app/assets/profile-avatars/` and embeds them into the binary at build time as
a lazily decoded archive. The source project and upstream notices are retained in
this directory.

`app/assets/profile-avatars/10000-*.jpg` are user-supplied bonus avatars
included with permission and are not part of the upstream Selene project.
