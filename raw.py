"""Temporary: like "reader_quality.py ask", and keeps what the model wrote."""
import asyncio, json, os, sys
from pathlib import Path
sys.path.insert(0, "docmind")
from scripts import reader_quality as rq
os.environ.update(DOCMIND_LLM_PROVIDER="gateway", DOCMIND_GATEWAY_URL="http://127.0.0.1:11434", DOCMIND_LLM_MODEL="qwen2.5:7b")
from docmind.agent import reader
from docmind.llm import gateway
source, name, part, parts, out = sys.argv[1:6]
raws = {}
class Recording(gateway.GatewayLLM):
    async def acomplete(self, messages, **options):
        raw = await super().acomplete(messages, **options)
        raws[json.loads(messages[1]["content"])["question"]] = raw
        return raw
gateway.GatewayLLM = Recording
reader.SYSTEM = Path(f"prompts/{name}.txt").read_text(encoding="utf-8")
questions = json.loads(Path(source).read_text())["questions"]
some = questions[int(part) - 1 :: int(parts)]
rows = asyncio.run(rq.ask_all(some, 1, 600.0))
rq.score(rows, {q["id"]: q for q in questions})
for row, q in zip(rows, some):
    row["raw"] = raws.get(q["question"])
Path(out).write_text(json.dumps({"name": name, "model": "qwen2.5:7b", "prompt_sha256": rq.digest(reader.SYSTEM),
    "questions_sha256": rq.digest(json.dumps(questions, sort_keys=True)), "rows": rows}, ensure_ascii=False, indent=1))
