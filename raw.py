"""Temporary: show what the model really wrote."""
import asyncio, json, os, sys
from pathlib import Path
sys.path.insert(0, "docmind")
from scripts import reader_quality as rq
os.environ.update(DOCMIND_LLM_PROVIDER="gateway", DOCMIND_GATEWAY_URL="http://127.0.0.1:11434", DOCMIND_LLM_MODEL="qwen2.5:7b")
from docmind.agent import reader
from docmind.llm import gateway
name, chosen, out = sys.argv[1:4]
raws = {}
class Recording(gateway.GatewayLLM):
    async def acomplete(self, messages, **options):
        raw = await super().acomplete(messages, **options)
        raws[json.loads(messages[1]["content"])["question"]] = raw
        return raw
gateway.GatewayLLM = Recording
reader.SYSTEM = Path(f"prompts/{name}.txt").read_text(encoding="utf-8")
questions = json.loads(Path("questions.json").read_text())["questions"]
wanted = json.loads(Path(f"{chosen}.json").read_text())
some = [q for q in questions if q["id"] in wanted]
rows = asyncio.run(rq.ask_all(some, 1, 600.0))
rq.score(rows, {q["id"]: q for q in questions})
for row, q in zip(rows, some):
    row["raw"] = raws.get(q["question"])
Path(out).write_text(json.dumps({"name": name, "rows": rows}, ensure_ascii=False, indent=1))
