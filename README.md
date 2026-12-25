# Hush - A private vault for your private files

![Hush](./screenshots/home.png)

Keep your documents, photos, videos, audio and text files encrypted behind one password. Everything stays on your computer.

## Installation

```bash
curl -fsSL https://raw.githubusercontent.com/Aman-in-GitHub/Hush/HEAD/install.sh | sh
```

Then open Hush from your app menu.

## How it works?

Your password goes through Argon2id with 512 MiB of memory, which makes guessing slow, and unlocks a random master key. Every file is encrypted with its own key using XChaCha20-Poly1305, and so are the names, folders and previews. Files open straight from the vault, and nothing unencrypted is saved unless you export it.
