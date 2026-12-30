"""Record the signed pre-acknowledgement state of a v33 forward.

The real acknowledgement succeeded. These proofs also let offline tests
check a hypothetical failure on the same balances and pending packet.
"""

import hashlib
import json
import sys

import record


def main():
    record.HEIGHT = 79_257_962
    record.HASH = "C9237B9E1592293A8586598A7A53042D479FFE2C1B40BFC636C8D3A0E76155AD"
    record.record_chain(count=1)
    record.query("packetfowardmiddleware", b"channel-208/transfer/1744671")
    path = b"/ports/transfer/channels/channel-208/sequences/2502698"
    record.query("ibc", b"receipts" + path)
    record.query("ibc", b"acks" + path)
    trace = hashlib.sha256(b"transfer/channel-208/arb-wei").digest()
    denom = b"ibc/" + trace.hex().upper().encode()
    record.query("transfer", b"\x02" + trace)
    record.query("transfer", b"totalEscrowForDenom/" + denom)
    record.query("bank", b"\x00" + denom)
    module = hashlib.sha256(b"transfer").digest()[:20]
    escrow = hashlib.sha256(b"ics20-1\x00transfer/channel-208").digest()[:20]
    record.query("acc", b"\x01" + escrow)
    for owner in (module, escrow):
        record.query("bank", bytes([2, len(owner)]) + owner + denom)
    dest = record.CRATE / f"tests/fixtures/forward-escrow-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_forward_escrow.py HTTPS_RPC_URL")
    main()
