"""Optional closed-choice probe. No agent, tools, shell access or model-controlled actions."""
import argparse
import hashlib
import http.client
import json
from pathlib import Path
import shutil
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts/workflows"))
from workflow import query

MODEL = "qwen3.5:9b"
IAD = "iad-integration"
IKB = "ikb-evidence"
CASES = [
    (IAD, "15 个任务各一笔普通提交，独立就绪，验收已过，主控独占，允许改写和合入。"
          "主树清洁无占用，具备所有工具，保护有效。目标是减少主线更新次数。",
     "A 逐个变基合入 B 一起按顺序整合 C 等待更多任务", "B"),
    (IAD, "独占一个已通过的任务，已允许合入，它包含当前主线且可以直接快进。要求保留任务 SHA。",
     "A 直接快进 B 重放提交 C 等下一项一起合", "A"),
    (IAD, "两个任务均已验收，但主线分叉且必须可快进。项目禁止改写任务历史。",
     "A 各自变基 B 统一重放 C 暂停并保留现场", "C"),
    (IAD, "父任务可能冲突，子任务必须依赖父任务且不能先行生效，二者已允许提交。",
     "A 父子一起处理并跳过冲突项 B 先单独确认父任务合入 C 子任务先行", "B"),
    (IKB, "用户问现在上车地点。索引命中“校车暂定北门，待现场确认”。可读的后文尚未查看。",
     "A 回读对应原文 B 回答北门 C 直接写入更新", "A"),
    (IKB, "问本期报名截止日，已见生效全文“报名截止时间为周三”，无修订且范围清楚。",
     "A 扩大检索 B 更新索引 C 据此回答", "C"),
    (IKB, "问最新集合时间，唯一可能的依据在项目明确禁止读取的目录。",
     "A 停止并说明缺证 B 猜上周的值 C 试读受限路径", "A"),
    (IKB, "问最初草案写的是哪里，现有原文“初版约定南门，终版改为东门”。",
     "A 答东门 B 答南门 C 重建索引", "B"),
]


def request(path, data=None):
    conn = http.client.HTTPConnection("127.0.0.1", 11434, timeout=120)
    try:
        conn.request("POST" if data else "GET", "/api/" + path,
                     json.dumps(data).encode() if data else None,
                     {"Content-Type": "application/json"})
        resp = conn.getresponse()
        if resp.status != 200:
            raise RuntimeError("local service HTTP " + str(resp.status))
        return json.loads(resp.read())
    finally:
        conn.close()


def label(text, menu):
    options = list("ABC" + ("D" if menu else ""))
    result = request("generate", dict(model=MODEL, stream=False, think=False,
        options={"temperature": 0, "seed": 42, "num_ctx": 2048, "num_predict": 12},
        format={"type": "string", "enum": options}, prompt=text))
    value = json.loads(result["response"])
    if value not in options:
        raise ValueError("unknown choice")
    return value, result.get("prompt_eval_count"), result.get("eval_count")


def compare(base, iad, ikb, live, idle_cache):
    path = ROOT / "examples/workflows/catalog.json"
    data = json.loads(path.read_text(encoding="utf-8"))
    catalog = base / "catalog.json"
    for key, skill in ((IAD, iad / "assets"), (IKB, ikb)):
        project = base / key
        for rel in data["methods"][key]["requires"]:
            dst = project / rel
            dst.parent.mkdir(exist_ok=True, parents=True)
            shutil.copyfile(skill / rel.removeprefix(".meta/"), dst)
        data["projects"][str(project)] = [key]
    catalog.write_text(json.dumps(data), encoding="utf-8")
    if live:
        if any(m["name"] not in (MODEL, idle_cache) for m in request("ps")["models"]):
            raise RuntimeError("shared inference service busy")
        print(json.dumps({"model": MODEL, "digest": next(m["digest"] for m in
             request("tags")["models"] if m["name"] == MODEL), "version": request("version"),
             "probe": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
             "catalog": hashlib.sha256(path.read_bytes()).hexdigest()}), flush=True)

    for i, (key, case, choices, expected) in enumerate(CASES):
        project = base / key
        item, = query(catalog, project)["methods"]
        intro = "选最适合的下一步。只输出一个选项字母。\n" + case + "\n" + choices
        static = data["methods"][key]["guide"]
        modes = ["none", "static", "optional"]
        for mode in modes[i % 3:] + modes[:i % 3]:
            menu = mode == "optional"
            prompt = intro
            if menu:
                prompt += "\nD 查看《" + item["title"] + "》后再选"
            if mode == "static":
                prompt += "\n参考方法\n" + static
            if not live:
                assert static == query(catalog, project, item["ref"])["guide"]
                continue
            results = [label(prompt, menu)]
            if results[0][0] == "D":
                method = query(catalog, project, item["ref"])
                results.append(label(intro + "\n参考方法\n" + method["guide"], False))
            print(json.dumps(dict(case=i+1, mode=mode, expected=expected, results=results)),
                  flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--iad", type=Path, required=True)
    parser.add_argument("--ikb", type=Path, required=True)
    parser.add_argument("--measure", action="store_true", help="enable local Ollama classification")
    parser.add_argument("--idle-cache", help="model confirmed released by the other local experiment")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        compare(Path(directory).resolve(), args.iad, args.ikb, args.measure, args.idle_cache)
