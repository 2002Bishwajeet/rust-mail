#!/usr/bin/env python3
"""Writes the GnuPG interop fixtures next to this script: two keys and messages GnuPG produced.

Alice is the reader (we hold her secret key, protected with PASSPHRASE); Bob is a GnuPG user
who writes to her. Keys and signatures are random, so rerunning rewrites every file.
Run: python3 crates/pgp/tests/fixtures/generate.py (needs gpg 2.2+).
"""

import os
import subprocess
import tempfile
from pathlib import Path

OUT = Path(__file__).resolve().parent
PASSPHRASE = "alice-passphrase"
ALICE = "Alice <alice@example.org>"
BOB = "Bob <bob@example.org>"
HEADERS = (
    "From: {BOB}\r\nTo: {ALICE}\r\nSubject: {subject}\r\n"
    "Date: Mon, 07 Dec 2026 10:00:00 +0000\r\nMessage-ID: <{slug}@example.org>\r\n"
    "MIME-Version: 1.0\r\n"
)


def gpg(home, *args, data=None, passphrase=""):
    cmd = ["gpg", "--homedir", home, "--batch", "--yes", "--pinentry-mode", "loopback",
           "--passphrase", passphrase, "--trust-model", "always", *args]
    return subprocess.run(cmd, input=data, check=True, capture_output=True).stdout


def make_key(home, uid, passphrase):
    gpg(home, "--quick-gen-key", uid, "ed25519", "cert,sign", "never", passphrase=passphrase)
    fpr = next(line.split(":")[9] for line in gpg(home, "--with-colons", "--list-keys", uid)
               .decode().splitlines() if line.startswith("fpr:"))
    gpg(home, "--quick-add-key", fpr, "cv25519", "encr", "never", passphrase=passphrase)
    return fpr


def headers(subject, slug):
    return HEADERS.format(BOB=BOB, ALICE=ALICE, subject=subject, slug=slug)


def write(name, content):
    (OUT / name).write_bytes(content if isinstance(content, bytes) else content.encode())


def main():
    with tempfile.TemporaryDirectory() as home:
        os.chmod(home, 0o700)
        # The minimum S2K count, so unlocking Alice's key is quick in debug-build tests.
        Path(home, "gpg-agent.conf").write_text("s2k-count 65536\n")
        alice = make_key(home, ALICE, PASSPHRASE)
        bob = make_key(home, BOB, "")
        write("alice.sec.asc", gpg(home, "--armor", "--export-secret-keys", alice,
                                   passphrase=PASSPHRASE))
        write("alice.pub.asc", gpg(home, "--armor", "--export", alice))
        write("bob.pub.asc", gpg(home, "--armor", "--export", bob))
        write("fingerprints.txt", f"alice {alice}\nbob {bob}\n")

        entity = ("Content-Type: text/plain; charset=utf-8\r\n"
                  "Content-Transfer-Encoding: 7bit\r\n\r\n"
                  "Hello Alice,\r\n\r\nthe plans are attached in my head.\r\n\r\nBob")
        signature = gpg(home, "--armor", "--textmode", "--detach-sign", "--local-user", bob,
                        data=entity.encode()).decode().replace("\n", "\r\n")
        write("mime-signed.eml", headers("Signed plans", "signed")
              + 'Content-Type: multipart/signed; micalg=pgp-sha256;\r\n'
              ' protocol="application/pgp-signature"; boundary="sig"\r\n\r\n'
              "This is an OpenPGP/MIME signed message (RFC 4880 and 3156)\r\n"
              f"--sig\r\n{entity}\r\n--sig\r\n"
              'Content-Type: application/pgp-signature; name="signature.asc"\r\n\r\n'
              f"{signature}\r\n--sig--\r\n")

        for slug, sign in (("mime-encrypted-signed", True), ("mime-encrypted", False)):
            args = ["--armor", "--encrypt", "--recipient", alice]
            if sign:
                args += ["--sign", "--local-user", bob]
            armored = gpg(home, *args, data=entity.encode()).decode().replace("\n", "\r\n")
            write(f"{slug}.eml", headers("Secret plans", slug)
                  + 'Content-Type: multipart/encrypted;\r\n'
                  ' protocol="application/pgp-encrypted"; boundary="enc"\r\n\r\n'
                  "This is an OpenPGP/MIME encrypted message (RFC 4880 and 3156)\r\n"
                  "--enc\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n\r\n"
                  '--enc\r\nContent-Type: application/octet-stream; name="encrypted.asc"\r\n\r\n'
                  f"{armored}\r\n--enc--\r\n")

        text = "Hello Alice,\n\n- inline plans\n"
        clearsigned = gpg(home, "--clearsign", "--local-user", bob, data=text.encode()).decode()
        write("inline-signed.eml", headers("Inline signed", "inline-signed")
              + "Content-Type: text/plain; charset=utf-8\r\n\r\n"
              + clearsigned.replace("\n", "\r\n"))
        encrypted = gpg(home, "--armor", "--encrypt", "--sign", "--recipient", alice,
                        "--local-user", bob, data=text.encode()).decode()
        write("inline-encrypted.eml", headers("Inline encrypted", "inline-encrypted")
              + "Content-Type: text/plain; charset=utf-8\r\n\r\n"
              + encrypted.replace("\n", "\r\n"))
        signed = gpg(home, "--armor", "--sign", "--local-user", bob, data=text.encode()).decode()
        write("inline-signed-message.eml", headers("Inline signed message", "inline-signed-message")
              + "Content-Type: text/plain; charset=utf-8\r\n\r\n"
              + signed.replace("\n", "\r\n"))


if __name__ == "__main__":
    main()
