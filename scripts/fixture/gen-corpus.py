#!/usr/bin/env python3
"""Writes the seed corpus to scripts/fixture/corpus/<mailbox>/NN-<slug>.eml.

Output is deterministic (fixed dates, Message-IDs and MIME boundaries), so rerunning it only
changes files when this script changes. Run: python3 scripts/fixture/gen-corpus.py
"""

import base64
import hashlib
import shutil
import struct
import zlib
from datetime import datetime, timedelta, timezone
from email import policy
from email.message import EmailMessage
from email.utils import format_datetime
from pathlib import Path

OUT = Path(__file__).resolve().parent / "corpus"
ALICE = "Alice Example <alice@rust-mail.test>"
BOB = "Bob Example <bob@rust-mail.test>"
CAROL = "Carol Jones <carol@example.org>"
DAVE = "Dave Müller <dave@example.net>"
NEWS = "Weekly Digest <news@lists.example.com>"
START = datetime(2026, 11, 2, 9, 0, tzinfo=timezone.utc)

written = {}


def message(n, sender, to, subject, **headers):
    msg = EmailMessage(policy=policy.SMTP)
    msg["From"] = sender
    msg["To"] = to
    msg["Subject"] = subject
    msg["Date"] = format_datetime(START + timedelta(hours=7 * n))
    msg["Message-ID"] = f"<{n}@corpus.rust-mail.test>"
    for name, value in headers.items():
        msg[name.replace("_", "-")] = value
    return msg


def save(mailbox, kind, msg):
    for i, part in enumerate(msg.walk()):
        if part.is_multipart():
            part.set_boundary(f"=_rm_{sum(written.values())}_{i}")
    written[mailbox] = written.get(mailbox, 0) + 1
    path = OUT / mailbox / f"{written[mailbox]:02}-{kind}.eml"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(msg.as_bytes())


def plain(n, mailbox, sender, to, subject, body, **headers):
    msg = message(n, sender, to, subject, **headers)
    msg.set_content(body)
    save(mailbox, "plain", msg)


def html(n, mailbox, sender, to, subject, body, alternative=True):
    msg = message(n, sender, to, subject)
    markup = f"<html><body><h1>{subject}</h1><p>{body}</p><p><a href=\"https://example.com/{n}\">Read more</a></p></body></html>"
    if alternative:
        msg.set_content(f"{subject}\n\n{body}\n\nRead more: https://example.com/{n}")
        msg.add_alternative(markup, subtype="html")
    else:
        msg.set_content(markup, subtype="html")
    save(mailbox, "html", msg)


def png(width, height, rgb):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    rows = b"".join(b"\0" + bytes(rgb) * width for _ in range(height))
    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b"")


def pdf(text):
    stream = f"BT /F1 18 Tf 72 720 Td ({text}) Tj ET".encode()
    return b"%PDF-1.4\n" + b"\n".join([
        b"1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj",
        b"2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj",
        b"3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R "
        b"/Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >> >> endobj",
        b"4 0 obj << /Length %d >> stream\n%s\nendstream endobj" % (len(stream), stream),
        b"trailer << /Root 1 0 R >>\n%%EOF\n",
    ])


def with_attachments(n, mailbox, sender, to, subject, body, files):
    msg = message(n, sender, to, subject)
    msg.set_content(body)
    for name, maintype, subtype, data in files:
        msg.add_attachment(data, maintype=maintype, subtype=subtype, filename=name)
    save(mailbox, "attachments", msg)


def armor(data):
    crc = 0xB704CE
    for byte in data:
        crc ^= byte << 16
        for _ in range(8):
            crc = (crc << 1) ^ 0x1864CFB if crc & 0x800000 else crc << 1
    b64 = base64.b64encode(data).decode()
    lines = [b64[i:i + 64] for i in range(0, len(b64), 64)]
    checksum = base64.b64encode((crc & 0xFFFFFF).to_bytes(3, "big")).decode()
    return "\n".join(["-----BEGIN PGP MESSAGE-----", "", *lines, "=" + checksum, "-----END PGP MESSAGE-----", ""])


def pgp_mime(n, mailbox, sender, to):
    """RFC 3156 §4 structure. The ciphertext is filler bytes in an SEIPD packet: decryptable
    GnuPG fixtures belong to the pgp crate (#10)."""
    filler = b"".join(hashlib.sha256(bytes([i])).digest() for i in range(4))
    packet = bytes([0xC0 | 18, len(filler) + 1, 1]) + filler
    msg = message(n, sender, to, "Encrypted: quarterly numbers", MIME_Version="1.0")
    msg.add_header("Content-Type", "multipart/encrypted", protocol="application/pgp-encrypted")
    control = EmailMessage(policy=policy.SMTP)
    control.set_content(b"Version: 1\n", maintype="application", subtype="pgp-encrypted", cte="7bit")
    control.add_header("Content-Description", "PGP/MIME version identification")
    payload = EmailMessage(policy=policy.SMTP)
    payload.set_content(armor(packet).encode(), maintype="application", subtype="octet-stream",
                        cte="7bit", disposition="inline", filename="encrypted.asc")
    payload.add_header("Content-Description", "OpenPGP encrypted message")
    msg.set_payload([control, payload])
    save(mailbox, "pgp", msg)


def inbox():
    senders = [BOB, CAROL, DAVE, NEWS]
    for n in range(10):
        plain(n, "INBOX", senders[n % 4], ALICE, f"Plain note {n + 1}",
              f"Hi Alice,\n\nThis is plain text message number {n + 1}.\n\nCheers\n")
    for n in range(10, 16):
        html(n, "INBOX", NEWS, ALICE, f"Digest issue {n - 9}", f"Highlights for issue {n - 9}.")
    for n in range(16, 18):
        html(n, "INBOX", CAROL, ALICE, f"HTML only {n - 15}", "This message has no text part.", alternative=False)
    with_attachments(18, "INBOX", BOB, ALICE, "Invoice attached", "The invoice is attached.\n",
                     [("invoice.pdf", "application", "pdf", pdf("Invoice 42"))])
    with_attachments(19, "INBOX", CAROL, ALICE, "Holiday photos", "Two pictures from the trip.\n",
                     [("sunset.png", "image", "png", png(4, 4, (250, 120, 40))),
                      ("sea.png", "image", "png", png(4, 4, (20, 90, 200)))])
    with_attachments(20, "INBOX", DAVE, ALICE, "Expenses spreadsheet", "Numbers for November.\n",
                     [("expenses.csv", "text", "csv", b"item,amount\ntrain,42.50\nhotel,180.00\n")])
    with_attachments(21, "INBOX", BOB, ALICE, "Meeting invite and notes", "See attached.\n",
                     [("notes.txt", "text", "plain", b"Agenda:\n1. Sync engine\n2. Store\n"),
                      ("agenda.pdf", "application", "pdf", pdf("Agenda"))])
    for n, subject in enumerate(["Grüße aus München", "日本語の件名テスト", "Привет из Москвы", "Party time 🎉"], 22):
        plain(n, "INBOX", DAVE, ALICE, subject, f"Non-ASCII subject: {subject}\n")
    pgp_mime(26, "INBOX", BOB, ALICE)


def thread():
    """Five messages, alternating INBOX and Sent, linked by In-Reply-To and References."""
    ids = []
    for i in range(5):
        n = 30 + i
        mine = i % 2 == 1
        headers = {}
        if ids:
            headers = {"In_Reply_To": ids[-1], "References": " ".join(ids)}
        subject = "Plans for the release" if i == 0 else "Re: Plans for the release"
        sender, to = (ALICE, BOB) if mine else (BOB, ALICE)
        plain(n, "Sent" if mine else "INBOX", sender, to, subject, f"Thread message {i + 1} of 5.\n", **headers)
        ids.append(f"<{n}@corpus.rust-mail.test>")


def archive():
    for n in range(40, 52):
        if n % 3 == 0:
            html(n, "Archive", NEWS, ALICE, f"Old digest {n}", "Archived newsletter.")
        else:
            plain(n, "Archive", CAROL, ALICE, f"Archived note {n}", f"Old message {n}.\n")


def sent():
    for n in range(60, 66):
        plain(n, "Sent", ALICE, [BOB, CAROL][n % 2], f"Sent note {n}", f"Alice wrote message {n}.\n")


if __name__ == "__main__":
    shutil.rmtree(OUT, ignore_errors=True)
    inbox()
    thread()
    archive()
    sent()
    print(", ".join(f"{box}: {count}" for box, count in sorted(written.items())))
