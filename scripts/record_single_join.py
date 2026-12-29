"""Record a single-asset Balancer join, its receipt and both keeper states."""

import json
import sys

import record


def capture():
    record.HEIGHT = 79_272_271
    record.HASH = "F5E80769D0D131127606A57C8DDB56C63B5419DBAADAE9BD3474690FC6D36EE8"
    signer = bytes.fromhex("09bf0e229c61e6f9d90cc949fe3778ddb00a05af")
    pool = bytes.fromhex("f89cc7a3f8ba70e7a42e135c96c321db3fc6685acdea0e4ccddfe31849fa0448")
    assets = (
        b"ibc/1480B8FD20AD5FCAE81EA87584D269547DD4D436843C1D20F15E00EB64743EF4",
        b"ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2",
    )
    record.pool_change(4, 3_430_672, signer, pool, assets, b"2026-12-27T18:08:21.996976613")


def main():
    capture()
    out = record.CRATE / f"tests/fixtures/single-join-{record.HEIGHT}.json"
    out.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_single_join.py HTTPS_RPC_URL")
    main()
