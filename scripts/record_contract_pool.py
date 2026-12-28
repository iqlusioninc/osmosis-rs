"""Record the signed v33 state queried by a trigger contract at 79,257,863."""

import json
import sys

import record


def main():
    record.HEIGHT = 79_257_862
    record.HASH = "69EB813184683C07314443DD534A42C60B97FEC4685AA0AA1DBA0229FACACE30"
    record.record_chain(count=1)
    pool_id = 3497
    record.query("gamm", b"\x02" + pool_id.to_bytes(8, "big"))
    record.query("poolmanager", b"\x02" + str(pool_id).encode())
    record.query("cosmwasmpool", b"\x01" + pool_id.to_bytes(8, "big"))
    dest = record.CRATE / f"tests/fixtures/cosmwasmpool-{record.HEIGHT}.json"
    dest.write_text(json.dumps(record.RESULTS, sort_keys=True, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    if len(sys.argv) != 2 or not sys.argv[1].startswith("https://"):
        sys.exit("Usage: python3 scripts/record_contract_pool.py HTTPS_RPC_URL")
    main()
