"""Muistio on LongMemEval_S, retrieval only, session level.

Reproduce (Python 3.10+, standard library only):

    curl -L -o longmemeval_s_cleaned.json \
      https://huggingface.co/datasets/xiaowu0162/longmemeval-cleaned/resolve/main/longmemeval_s_cleaned.json
    cargo build --release
    python bench/longmemeval.py longmemeval_s_cleaned.json --muistio target/release/muistio

For each question that has an answer (the 30 abstention questions are
excluded, as in LongMemEval's own retrieval metrics), every haystack session
becomes one memory in a fresh database (restored from an export document),
the question goes through `muistio search`, and the ranked sessions are
scored against `answer_session_ids`. As a reference, the same sessions are
ranked by plain Okapi BM25 (k1 1.5, b 0.75, lowercase word tokens).

Metrics follow LongMemEval's print_retrieval_metrics.py: recall_any@k (some
evidence session in the top k), recall_all@k (every evidence session in the
top k) and ndcg_any@k. No language model is involved anywhere.

Dataset: LongMemEval (Wu et al., ICLR 2025), MIT licence,
https://github.com/xiaowu0162/LongMemEval
"""
import argparse
import json
import math
import os
import re
import sqlite3
import subprocess
import tempfile
import time
from collections import Counter, defaultdict

WORD = re.compile(r"\w+", re.UNICODE)
KS = (5, 10)


def okapi(docs, query, k1=1.5, b=0.75):
    toks = [WORD.findall(d.lower()) for d in docs]
    avg = sum(map(len, toks)) / len(toks)
    df = Counter(t for ts in toks for t in set(ts))
    n = len(docs)
    q = WORD.findall(query.lower())
    scores = []
    for ts in toks:
        tf = Counter(ts)
        s = 0.0
        for t in q:
            if t in tf:
                idf = math.log(1 + (n - df[t] + 0.5) / (df[t] + 0.5))
                s += idf * tf[t] * (k1 + 1) / (tf[t] + k1 * (1 - b + b * len(ts) / avg))
        scores.append(s)
    return sorted(range(n), key=lambda i: -scores[i])


def metrics(ranked, gold, k):
    top = ranked[:k]
    hit = [1 if s in gold else 0 for s in top]
    dcg = sum(h / math.log2(i + 2) for i, h in enumerate(hit))
    idcg = sum(1 / math.log2(i + 2) for i in range(min(len(gold), k)))
    return {
        f"recall_any@{k}": float(any(hit)),
        f"recall_all@{k}": float(all(g in top for g in gold)),
        f"ndcg_any@{k}": dcg / idcg if idcg else 0.0,
    }


def muistio_ranking(muistio, work, question):
    sids = question["haystack_session_ids"]
    memories = []
    for sid, date, sess in zip(sids, question["haystack_dates"], question["haystack_sessions"]):
        body = "\n".join(f"{t['role']}: {t['content']}" for t in sess)[:190000]
        first = next((t["content"] for t in sess if t["role"] == "user"), "")
        memories.append({
            "kind": "event",
            "title": f"Session {date}: " + " ".join(first.split())[:200],
            "body": body,
            "project": None,
            "status": "active",
            "source_key": f"lme:{sid}",
            "aliases": [],
            "anchors": [],
        })
    db = os.path.join(work, f"{question['question_id']}.db")
    doc = os.path.join(work, "restore.json")
    with open(doc, "w", encoding="utf-8") as f:
        json.dump({"format": "muistio-export", "version": 1, "memories": memories}, f)
    subprocess.run([muistio, "--db", db, "restore", doc], capture_output=True, check=True)
    t0 = time.perf_counter()
    out = subprocess.run(
        [muistio, "--db", db, "search", "--all-projects", "--limit", "50", question["question"]],
        capture_output=True, text=True, encoding="utf-8", check=True,
    ).stdout
    ms = 1000 * (time.perf_counter() - t0)
    con = sqlite3.connect(db)
    sid_of = {i: k[len("lme:"):] for i, k in con.execute("SELECT id, source_key FROM memory")}
    con.close()
    ranked = [sid_of[int(x)] for x in re.findall(r"#(\d+)\s", out) if int(x) in sid_of]
    return ranked, ms


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("data")
    ap.add_argument("--muistio", default="muistio")
    ap.add_argument("--limit", type=int)
    args = ap.parse_args()
    # A relative path is resolved here: the subprocess does not search it.
    if os.sep in args.muistio or "/" in args.muistio:
        args.muistio = os.path.abspath(args.muistio)
    with open(args.data, encoding="utf-8") as f:
        data = [q for q in json.load(f) if not q["question_id"].endswith("_abs")]
    if args.limit:
        data = data[: args.limit]
    totals = defaultdict(lambda: defaultdict(list))
    by_type = defaultdict(lambda: defaultdict(list))
    times = []
    with tempfile.TemporaryDirectory() as work:
        for n, q in enumerate(data):
            sids = q["haystack_session_ids"]
            texts = ["\n".join(f"{t['role']}: {t['content']}" for t in s) for s in q["haystack_sessions"]]
            mu, ms = muistio_ranking(args.muistio, work, q)
            times.append(ms)
            bm = [sids[i] for i in okapi(texts, q["question"])]
            gold = set(q["answer_session_ids"])
            for name, ranked in (("muistio", mu), ("okapi_bm25", bm)):
                for k in KS:
                    for m, v in metrics(ranked, gold, k).items():
                        totals[name][m].append(v)
                        by_type[(name, q["question_type"])][m].append(v)
            if (n + 1) % 50 == 0:
                print(f"{n + 1}/{len(data)}", flush=True)
    keys = [f"{m}@{k}" for k in KS for m in ("recall_any", "recall_all", "ndcg_any")]
    print(f"\nLongMemEval_S, session level, {len(data)} questions")
    print(f"{'method':12}" + "".join(f"{k:>15}" for k in keys))
    for name, ms in totals.items():
        print(f"{name:12}" + "".join(f"{sum(ms[k]) / len(ms[k]):15.3f}" for k in keys))
    types = sorted({t for (_, t) in by_type})
    print("\nrecall_all@5 by question type")
    print(f"{'method':12}" + "".join(f"{t[:24]:>26}" for t in types))
    for name in totals:
        print(f"{name:12}" + "".join(
            f"{sum(by_type[(name, t)]['recall_all@5']) / len(by_type[(name, t)]['recall_all@5']):26.3f}" for t in types))
    times.sort()
    print(f"\nmuistio search, whole process: p50 {times[len(times) // 2]:.0f} ms, "
          f"p95 {times[int(len(times) * 0.95)]:.0f} ms")


if __name__ == "__main__":
    main()
