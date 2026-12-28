"""Capture a returning voucher and a returning native token."""

import hashlib
import json
import sys

import record


def capture(height, anchor, recipient, channel, sequence, base):
    record.RESULTS.clear()
    record.HEIGHT, record.HASH = height, anchor
    record.record_chain()
    recipient = bytes.fromhex(recipient)
    escrow = hashlib.sha256(b"ics20-1\0transfer/" + channel.encode()).digest()[:20]
    record.query("acc", b"\x01" + recipient)
    if base.startswith(b"transfer/"):
        trace = hashlib.sha256(base).digest()
        denom = b"ibc/" + trace.hex().upper().encode()
        record.query("transfer", b"\x02" + trace)
    else:
        denom = base
        record.query("tokenfactory", b"denoms|" + denom + b"|beforesendhook")
    for height in (record.HEIGHT, record.HEIGHT + 1):
        for address in (escrow, recipient):
            record.query("bank", b"\x02\x14" + address + denom, height)
        record.query("bank", b"\x00" + denom, height)
        record.query("transfer", b"totalEscrowForDenom/" + denom, height)
    ack = f"acks/ports/transfer/channels/{channel}/sequences/{sequence}".encode()
    record.query("ibc", ack, record.HEIGHT + 1)
    dest = record.CRATE / f"tests/fixtures/unescrow-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_unescrow.py ARCHIVE_RPC")
    capture(
        79_258_156,
        "0A3DD7F725F9E3F88762436BF8D3E774EF10356213F8CCA14DBDDA0A2A6227B4",
        "2f181ad17b931b3238272cece8ab4e099e081567", "channel-122", 677_926,
        b"transfer/channel-212/ucrbrus",
    )
    capture(
        79_258_667,
        "FEEEAB716DAB2F23D20BC9D904CBF6560CBE234B0D702E4AA42FE99FB54933D8",
        "ed342adef9aa135037413aeb1ffab03381ee8c54", "channel-19774", 494_127,
        b"factory/osmo1f5vfcph2dvfeqcqkhetwv75fda69z7e5c2dldm3kvgj23crkv6wqcn47a0/umilkTIA",
    )
