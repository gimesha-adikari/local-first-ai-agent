"""Compare the answers of two real-model product logs, question by question.

Usage: python3 -I compare_answers.py RECORDED.log NEW.log

Each log holds `ASK {json}` lines (see 06-C2a2). Answers are compared by
`(group, set, id)`; an id repeats across the frozen and paraphrase sets. Only answers and outcomes are compared; nothing is printed that
is not already in the recorded evidence.
"""
import json
import sys


def read(path):
    found = {}
    with open(path, encoding="utf-8") as log:
        for line in log:
            if "ASK " in line:
                ask = json.loads(line[line.index("ASK ") + 4:])
                key = (ask["group"], ask.get("set", ""), ask["id"])
                assert key not in found, key
                found[key] = ask
    return found


def main():
    recorded, new = read(sys.argv[1]), read(sys.argv[2])
    same, different = 0, []
    for key, old in recorded.items():
        now = new.get(key)
        if now is None:
            different.append((key, "missing", old["answer"], None))
        elif (old["answer"], old.get("cut")) == (now["answer"], now.get("cut")):
            same += 1
        else:
            different.append((key, "different", old["answer"], now["answer"]))
    extra = sorted(set(new) - set(recorded))
    print(f"recorded {len(recorded)}, new {len(new)}, identical {same}, "
          f"different {len(different)}, only in new {len(extra)}")
    for key, kind, old, now in different:
        print(f"  {key[0]}/{key[1]}/{key[2]} {kind}: recorded={old!r} new={now!r}")
    sys.exit(1 if different else 0)


main()
