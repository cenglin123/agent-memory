"""Pass one selected hit from a memory_search result to memory_read, without I/O on the source."""
import json
import sys


def read_request(response: dict, number: int) -> dict:
    """Select by 1-based position in this exact response. Never choose a hit for the caller."""
    if not isinstance(response, dict) or response.get("errors") != []:
        raise ValueError("expected a successful search response")
    hits = response.get("results")
    if not isinstance(hits, list) or type(number) is not int or not 1 <= number <= len(hits):
        raise ValueError("select an existing hit by its 1-based position")
    hit = hits[number - 1]
    ref = hit.get("ref") if isinstance(hit, dict) else None
    if not isinstance(ref, dict) or not all(
        isinstance(ref.get(key), str) and ref[key] and ref[key] == hit.get(key)
        for key in ("source_id", "source_kind")
    ):
        raise ValueError("expected a matching hit and ref object")
    # The AM reader validates the opaque locator, fingerprint, and permissions.
    return {"ref": ref}


def unique(pairs):
    obj = dict(pairs)
    if len(obj) != len(pairs):
        raise ValueError("duplicate keys")
    return obj


if __name__ == "__main__":
    try:
        if len(sys.argv) != 2 or not sys.argv[1].isascii() or not sys.argv[1].isdigit():
            raise ValueError("missing selection")
        response = json.loads(sys.stdin.buffer.read().decode("utf-8-sig"), object_pairs_hook=unique)
        print(json.dumps(read_request(response, int(sys.argv[1])), allow_nan=False))
    except (ValueError, RecursionError):
        sys.exit("No request produced. Check the search response and the selected hit number.")
