"""Loopback-only local management UI for suite-recall (Python stdlib only).

Security posture:
- binds only to 127.0.0.1;
- rejects non-loopback Host; a present POST Origin must be the exact loopback
  origin of the request Host (absent Origin is allowed only with valid CSRF);
- Referrer-Policy is same-origin: no Referer leaks cross-origin while Chromium
  still sends the real Origin on same-origin form POSTs;
- all state-changing actions are POST with a per-process CSRF token in a hidden
  form field plus an HttpOnly SameSite=Strict cookie;
- all dynamic text is HTML-escaped; no inline scripts or external resources;
- strict CSP, nosniff, frame denial and no-store headers on every response.
"""

from __future__ import annotations

import hmac
import html
import http.cookies
import secrets
import threading
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any
from urllib.parse import parse_qs, quote, urlencode, urlsplit

import suite_recall_engine as engine


PROVENANCE_BOUNDARY_TEXT = (
    "来源边界：输入仅声明来源。所有来源标签（owner / interactive / 无召回污染等）均为合成输入的自报声明"
    "（self-declared），未对归档或 Learning gate 独立核验，provenance_verified=false。"
    "抽取、批准、拒绝、延期、解除及偏好画像启用/纠正/撤回均只处理这些自报的显式合成材料，"
    "不代表来源真实性或归档事实已获验证。"
)

NOTICE_TEXT = {
    "review_approve": "已保存审核决定：批准（仅本地治理记录，不自动晋升、不改写权威规则）。",
    "review_reject": "已拒绝，并写入 Learning 拒绝资格与本地决定账本。",
    "review_defer": "已延期，并写入 Learning 治理账本。",
    "review_clear": "已解除资格，候选回到待审核状态。",
    "profile_enable": "已显式启用偏好画像。",
    "profile_disable": "已停用偏好画像；再次显式启用会恢复未单项撤回的已批准偏好，单项撤回的偏好不会恢复。",
    "profile_corrected": "已保存画像纠正。",
    "profile_item_withdrawn": "已从画像撤回该偏好；单项撤回持久生效，重新启用画像也不会恢复。",
}

CSS = """
:root{--bg:#f4f1ea;--panel:#fffdf8;--ink:#17211f;--muted:#5c6b66;--line:#d9d3c5;
--accent:#176b5b;--accent-2:#0f4d43;--warn:#9a4b16;--danger:#9f2434;--blue:#2b5481;
--shadow:0 10px 30px rgba(30,40,36,.07)}
*{box-sizing:border-box}
body{margin:0;background:linear-gradient(180deg,#f7f4ed 0,#f1eee6 28rem);color:var(--ink);
font:15px/1.55 "Segoe UI","Microsoft YaHei",system-ui,sans-serif}
a{color:var(--accent-2);text-decoration:none}a:hover{text-decoration:underline}
header.top{position:sticky;top:0;z-index:5;background:rgba(247,244,237,.92);backdrop-filter:blur(8px);
border-bottom:1px solid var(--line)}
.nav{max-width:1120px;margin:0 auto;padding:14px 24px;display:flex;align-items:center;gap:22px;flex-wrap:wrap}
.brand{font-weight:800;letter-spacing:.04em;font-size:17px;color:var(--ink)}
.brand small{display:block;font-weight:500;color:var(--muted);letter-spacing:0;font-size:12px}
.nav a.navlink{padding:6px 10px;border-radius:8px}
.nav a.navlink:hover{background:#e8e2d5;text-decoration:none}
.spacer{flex:1}.pill{display:inline-flex;align-items:center;padding:2px 9px;border-radius:999px;
font-size:12px;font-weight:700;border:1px solid transparent;white-space:nowrap}
.pill.off{background:#ece7da;color:#61584a;border-color:#d8cfbb}.pill.on{background:#dcefe9;color:#0e594c;border-color:#a9d4c7}
.pill.pending{background:#fff1d6;color:#825007;border-color:#efd09c}
.pill.approved{background:#dcefe9;color:#0e594c;border-color:#a9d4c7}
.pill.rejected{background:#f8dee2;color:#861c2b;border-color:#e6adb7}
.pill.deferred{background:#e4e9f5;color:#294a78;border-color:#b9c7e3}
.pill.expired,.pill.superseded{background:#e9e5e0;color:#5a5045;border-color:#cec5b9}
.pill.conflict{background:#fbe5d4;color:#85400f;border-color:#e6bea0}
main{max-width:1120px;margin:0 auto;padding:28px 24px 70px}
h1{font-size:30px;line-height:1.2;margin:6px 0 10px;letter-spacing:-.02em}
h2{font-size:21px;margin:30px 0 12px}h3{font-size:16px;margin:0 0 8px}
p.lede{color:var(--muted);max-width:75ch;margin:0 0 18px}
.card{background:var(--panel);border:1px solid var(--line);border-radius:16px;padding:20px;
box-shadow:var(--shadow);margin:14px 0}
.grid{display:grid;grid-template-columns:repeat(auto-fit,minmax(260px,1fr));gap:16px}
.project-card{display:block;color:inherit}.project-card:hover{text-decoration:none;border-color:#b9ad96;transform:translateY(-1px)}
.project-card .big{font-size:22px;font-weight:750;margin:4px 0}
.muted{color:var(--muted)}.small{font-size:13px}.mono{font-family:Consolas,"Cascadia Mono",monospace;font-size:12px;word-break:break-all}
.row{display:flex;gap:10px;align-items:center;flex-wrap:wrap}.between{justify-content:space-between}
.notice{border:1px solid #9fcbbf;background:#e8f4f0;color:#0d5146;border-radius:12px;padding:12px 15px;margin:14px 0}
.boundary{border:1px solid #d9b36c;background:#fff6df;color:#4f3608;border-radius:12px;padding:11px 15px;margin:0 0 16px;font-size:14px;font-weight:600;line-height:1.6}
.boundary-inline{margin:8px 0 0;color:#6b4300}
.chip.unverified{background:#fff1d6;color:#6b4300;border-color:#d9b36c}
.error{border:1px solid #e2aab4;background:#fbeaed;color:#7c1b2b}
.scenario{border-top:1px solid var(--line);padding-top:20px;margin-top:22px}
.candidate{border:1px solid var(--line);border-radius:14px;padding:16px;margin:12px 0;background:#fffefb}
.claim{font-size:17px;font-weight:700;margin:8px 0 6px;overflow-wrap:anywhere}
.meta{display:flex;gap:7px;flex-wrap:wrap;align-items:center;margin:6px 0}
.chip{font-size:12px;background:#f0ece2;border:1px solid #ded6c4;border-radius:6px;padding:1px 7px;color:#51493d}
.reasons{margin:8px 0;padding-left:19px;color:#5a4a3e}.reasons li{margin:2px 0}
details{border:1px dashed #d5ccba;border-radius:10px;padding:8px 12px;margin:10px 0;background:#fcfaf4}
summary{cursor:pointer;font-weight:650;color:#485750}
ul.evidence{padding-left:18px;margin:8px 0}ul.evidence li{margin:6px 0}
form.filters{display:flex;gap:10px;flex-wrap:wrap;align-items:end;margin:12px 0}
label{display:block;font-size:12px;font-weight:650;color:#4d5e58;margin-bottom:3px}
input[type=text],select,textarea{width:100%;border:1px solid #cfc5b2;border-radius:8px;background:#fff;padding:7px 9px;
font:inherit;color:var(--ink)}
input[type=text]:focus,select:focus,textarea:focus{outline:2px solid #74b5a7;border-color:#4a9a8a}
.field{min-width:170px;flex:1}.field.narrow{max-width:190px;flex:0 1 190px}
button{border:0;border-radius:9px;padding:8px 13px;font:inherit;font-weight:700;cursor:pointer;background:var(--accent);color:white}
button:hover{background:var(--accent-2)}button.secondary{background:#e3ded2;color:#26332f}
button.secondary:hover{background:#d5cebe}button.danger{background:var(--danger)}button.danger:hover{background:#7f1a28}
button.ghost{background:#fff;color:var(--accent-2);border:1px solid #b6cfc7}button.ghost:hover{background:#edf6f3}
form.actionform{border:1px solid #e2dacb;border-radius:11px;padding:13px;margin:10px 0;background:#faf7ef}
form.actionform .fields{display:flex;gap:10px;flex-wrap:wrap;align-items:end}
form.actionform .actions{display:flex;gap:8px;margin-top:9px}
.split{display:grid;grid-template-columns:1.1fr .9fr;gap:18px}@media(max-width:800px){.split{grid-template-columns:1fr}}
.profile-item{border:1px solid var(--line);border-radius:14px;padding:16px;margin:12px 0;background:#fffefb}
.rule{background:#f4efe2;border-left:4px solid #9b7a3c;border-radius:8px;padding:10px 13px;margin:8px 0}
.rule strong{display:block;font-size:12px;color:#6d5427;text-transform:uppercase;letter-spacing:.05em}
table.counts{border-collapse:collapse;width:100%;margin:8px 0}table.counts td,table.counts th{
border-bottom:1px solid var(--line);padding:6px 8px;text-align:left;font-size:13px}
.empty{color:var(--muted);font-style:italic;padding:8px 0}
footer{max-width:1120px;margin:0 auto;padding:0 24px 40px;color:var(--muted);font-size:12px}
"""


def esc(value: Any) -> str:
    return html.escape("" if value is None else str(value), quote=True)


def csrf_field(token: str) -> str:
    return f'<input type="hidden" name="csrf" value="{esc(token)}">'


def hidden_field(name: str, value: Any) -> str:
    return f'<input type="hidden" name="{esc(name)}" value="{esc(value)}">'


def select_field(name: str, label: str, value: str, options: list[tuple[str, str]]) -> str:
    opts = "".join(
        f'<option value="{esc(opt_value)}"{" selected" if opt_value == value else ""}>{esc(opt_label)}</option>'
        for opt_value, opt_label in options
    )
    return f'<div class="field narrow"><label for="{esc(name)}">{esc(label)}</label><select id="{esc(name)}" name="{esc(name)}">{opts}</select></div>'


def page_shell(title: str, body: str, app: "ManagementApp", profile_enabled: bool) -> str:
    profile_pill = (
        '<span class="pill on">画像：已启用</span>' if profile_enabled
        else '<span class="pill off">画像：关闭（默认）</span>'
    )
    return f"""<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{esc(title)} · Suite Recall</title>
<style>{CSS}</style></head>
<body>
<header class="top"><nav class="nav" aria-label="主导航">
<a class="brand" href="/">Suite Recall<small>离线经验治理 · 本地管理</small></a>
<a class="navlink" href="/">项目总览</a>
<a class="navlink" href="/profile">偏好画像</a>
<span class="spacer"></span>{profile_pill}
</nav></header>
<main><div class="boundary" role="note" data-provenance-boundary="unverified">{esc(PROVENANCE_BOUNDARY_TEXT)}</div>{body}</main>
<footer>仅绑定 127.0.0.1 · 所有动态文本均转义 · 无外部资源、无远程模型 · 来源标签均为输入自报、未独立核验（provenance_verified=false） · 批准仅记录本地决定，不自动晋升，不覆盖权威规则。</footer>
</body></html>"""


def error_body(title: str, message: str) -> str:
    return f"""<div class="card"><h1>{esc(title)}</h1>
<p class="lede">{esc(message)}</p><p><a href="/">返回项目总览</a></p></div>"""


def render_review_form(
    token: str,
    candidate_key: str,
    action: str,
    title: str,
    *,
    reviewer: str = "local-reviewer",
    reason_required: bool = True,
    reason_optional: bool = False,
    counterexample: bool = False,
    owner_trigger: bool = False,
) -> str:
    reason_label = "原因" + ("" if reason_required else "（可选）")
    reason_attr = " required" if reason_required else ""
    extra = ""
    if counterexample:
        extra += (
            '<div class="field"><label>反例（必填）</label>'
            '<input type="text" name="counterexample" required maxlength="1000" '
            'placeholder="写明一个具体的反例"></div>'
        )
    if owner_trigger:
        extra += (
            '<div class="field"><label>复核负责人（必填）</label>'
            '<input type="text" name="owner" required maxlength="1000"></div>'
            '<div class="field"><label>复核触发条件（必填）</label>'
            '<input type="text" name="trigger" required maxlength="1000"></div>'
        )
    return f"""<form class="actionform" method="post" action="/review">
{csrf_field(token)}{hidden_field('candidate_key', candidate_key)}
{hidden_field('action', action)}
<h3>{esc(title)}</h3>
<p class="small boundary-inline">操作边界：批准、延期、拒绝与解除只针对输入自报的显式合成材料，来源标签未独立核验（provenance_verified=false）；批准仅写入本地治理记录，不自动晋升、不改写权威规则。</p>
<div class="fields">
<div class="field narrow"><label>审核人（必填）</label>
<input type="text" name="reviewer" required maxlength="120" value="{esc(reviewer)}"></div>
<div class="field"><label>{esc(reason_label)}</label>
<input type="text" name="reason" maxlength="1000" value=""{reason_attr}></div>
{extra}
</div>
<div class="actions"><button type="submit" class="{'danger' if action == 'reject' else 'secondary' if action == 'defer' else ''}">{esc(title)}</button></div>
</form>"""


def render_candidate_card(candidate: dict[str, Any], token: str, now_text: str) -> str:
    status = candidate["status"]
    status_labels = {
        "pending": "待审核", "approved": "已批准", "rejected": "已拒绝",
        "deferred": "已延期", "expired": "已过期", "superseded": "已被更正替代",
        "conflict": "存在冲突",
    }
    badges = [
        f'<span class="pill {esc(status)}">{esc(status_labels.get(status, status))}</span>',
        '<span class="chip unverified">来源：输入自报 · 未独立核验 · provenance_verified=false</span>',
        f'<span class="chip">{esc(candidate["target_kind"])}</span>',
        f'<span class="chip">主题：{esc(candidate["topic"])}</span>',
        f'<span class="chip">来源规则：{esc(candidate["extractor_rule"])}</span>',
    ]
    reasons_html = ""
    if candidate["reasons"]:
        reasons_html = '<ul class="reasons">' + "".join(
            f"<li>{esc(reason)}</li>" for reason in candidate["reasons"]
        ) + "</ul>"
    sources = "".join(f"<li><strong>{esc(src['message_id'])}</strong> · {esc(src['ref'])}</li>"
                      for src in candidate["sources"])
    evidence_items = "".join(
        "<li><span class='mono'>" + esc(ev["ref"]) + "</span> · " + esc(ev["observed_at"]) +
        f" · {esc(ev['origin_class'])}/{esc(ev['session_kind'])}/{esc(ev['evidence_kind'])}" +
        f" · tainted={esc(str(ev['recall_taint']).lower())}" +
        f"<div class='mono muted'>span {esc(ev['span_sha256'])} · generation {esc(ev['archive_generation'])}</div></li>"
        for ev in candidate["evidence"]
    )
    conflicts_html = ""
    if candidate["rule_conflicts"]:
        conflicts_html += "<p class='small'><strong>权威规则冲突：</strong>" + "；".join(
            f"{esc(item['rule_id'])}（{esc(item['topic'])}）" for item in candidate["rule_conflicts"]
        ) + "</p>"
    if candidate["conflicts_with"]:
        conflicts_html += "<p class='small'><strong>同主题冲突候选：</strong>" + esc(", ".join(candidate["conflicts_with"])) + "</p>"
    if candidate["superseded_by"]:
        conflicts_html += "<p class='small'><strong>被以下候选替代：</strong>" + esc(", ".join(candidate["superseded_by"])) + "</p>"
    explain_html = "".join(
        f"<li><span class='chip'>{esc(item['kind'])}</span> {esc(item['text'])}</li>"
        for item in candidate["explanation"]
    )
    forms = ""
    if status == "pending":
        forms += render_review_form(token, candidate["candidate_key"], "approve", "批准", reason_required=True)
        forms += render_review_form(token, candidate["candidate_key"], "defer", "延期复核", reason_required=False, owner_trigger=True)
    if status in {"pending", "approved", "conflict", "expired"}:
        forms += render_review_form(token, candidate["candidate_key"], "reject", "拒绝", reason_required=True, counterexample=True)
    if status in {"rejected", "deferred"}:
        forms += render_review_form(token, candidate["candidate_key"], "clear", "解除资格并重开", reason_required=True)
    decision_html = ""
    if candidate["latest_decision"]:
        dec = candidate["latest_decision"]
        decision_html = (
            f"<p class='small muted'>最新本地决定：{esc(dec['action'])} · {esc(dec['actor'])} · "
            f"{esc(dec['recorded_at'])} · {esc(dec['reason'])}</p>"
        )
    if candidate.get("correction"):
        corr = candidate["correction"]
        decision_html += (
            f"<p class='small muted'>画像纠正：{esc(corr['claim'])}（{esc(corr['actor'])} · {esc(corr['recorded_at'])}）</p>"
        )
    return f"""<article class="candidate">
<div class="meta">{''.join(badges)}</div>
<div class="claim">{esc(candidate['claim'])}</div>
<div class="small muted mono">candidate_key {esc(candidate['candidate_key'])} · Learning {esc(candidate['learning_candidate_id'])} · Learning 状态 {esc(candidate['learning_state'])}</div>
<p class="small boundary-inline">来源证据边界：输入仅声明来源；以下 ref 与来源标签仅为显式合成输入的自报声明，未独立核验（provenance_verified=false）。</p>
{reasons_html}{conflicts_html}{decision_html}
<details><summary>来源证据（{len(candidate['evidence'])}）</summary>
<p class="small muted">显式合成输入的自报标签（owner / interactive / 无召回污染 为输入声明，未对归档或 Learning gate 独立核验，provenance_verified=false）；仅提取明确标记的陈述，推测、非用户、合成与无标记内容跳过。</p>
<ul class="evidence">{evidence_items}</ul><p class="small muted">消息：{sources}</p></details>
<details><summary>可解释轨迹</summary><p class="small muted">以下解释逐条保留输入自报标签与未验证边界（provenance_verified=false），仅供回读，不构成独立核验。</p><ul class="evidence">{explain_html}</ul></details>
<details class="actions"><summary>审核操作</summary>{forms}</details>
</article>"""


def render_project(
    app: "ManagementApp", project: dict[str, Any], scenarios: list[dict[str, Any]],
    candidates: list[dict[str, Any]], rules: list[dict[str, Any]], skipped: list[dict[str, Any]],
    filters: dict[str, str], notice: str | None, evaluated_at: str,
) -> str:
    by_scenario: dict[str, list[dict[str, Any]]] = {}
    for candidate in candidates:
        by_scenario.setdefault(candidate["scenario_id"], []).append(candidate)
    filters_html = f"""<form class="filters card" method="get" action="/project">
{hidden_field('project_id', project['project_id'])}
{select_field('status', '状态', filters.get('status', ''), [
    ('', '全部状态'), ('pending', '待审核'), ('approved', '已批准'), ('rejected', '已拒绝'),
    ('deferred', '已延期'), ('expired', '已过期'), ('superseded', '已被替代'), ('conflict', '存在冲突'),
])}
{select_field('conflict', '冲突解释', filters.get('conflict', ''), [
    ('', '全部'), ('peer', '同主题冲突'), ('authority', '权威规则冲突'),
    ('superseded', '已被替代'), ('none', '无冲突/无替代'),
])}
<div class="field narrow"><label for="source">来源（消息 ID / ref / actor）</label>
<input id="source" type="text" name="source" maxlength="200" value="{esc(filters.get('source', ''))}"></div>
<div class="row"><button type="submit">筛选</button><a class="small" href="/project?project_id={quote(project['project_id'])}">清除筛选</a></div>
</form>"""
    scenario_html_parts: list[str] = []
    rules_by_scenario: dict[str, list[dict[str, Any]]] = {}
    for rule in rules:
        if rule.get("scenario_id"):
            rules_by_scenario.setdefault(rule["scenario_id"], []).append(rule)
    for scenario in scenarios:
        scen_candidates = [c for c in by_scenario.get(scenario["scenario_id"], [])]
        scen_candidates.sort(key=lambda c: (c["topic"], c["candidate_key"]))
        rules_parts = "".join(
            f"<div class='rule'><strong>权威规则 · {esc(rule['rule_id'])}</strong>{esc(rule['statement'])}</div>"
            for rule in rules if rule["project_id"] == project["project_id"]
            and (rule.get("scenario_id") is None or rule.get("scenario_id") == scenario["scenario_id"])
        )
        if not scen_candidates:
            entries = '<p class="empty">当前筛选下该场景没有候选。</p>'
        else:
            entries = "".join(render_candidate_card(c, app.token, evaluated_at) for c in scen_candidates)
        expiry = f" · 到期 {esc(scenario['expires_at'])}" if scenario.get("expires_at") else ""
        scenario_html_parts.append(f"""<section class="scenario" id="scenario-{esc(scenario['scenario_id'])}">
<h2>{esc(scenario['title'])}</h2>
<p class="lede">{esc(scenario['summary'])}</p>
<p class="small muted mono">scenario {esc(scenario['scenario_id'])}{expiry}</p>
{rules_parts}
{entries}</section>""")
    skipped_for_project = [item for item in skipped if item["project_id"] == project["project_id"]]
    skipped_html = ""
    if skipped_for_project:
        skipped_html = (
            '<details class="card"><summary>已拒绝/跳过的输入（' + str(len(skipped_for_project)) + '）</summary>'
            '<ul class="evidence">' + "".join(
                f"<li><strong>{esc(item['message_id'])}</strong> · {esc(item['role'])} · "
                f"<span class='chip'>{esc(item['reason'])}</span></li>"
                for item in skipped_for_project
            ) + "</ul></details>"
        )
    notice_html = f'<div class="notice" role="status">{esc(notice)}</div>' if notice else ""
    body = f"""<p class="small"><a href="/">项目总览</a> / {esc(project['name'])}</p>
<h1>{esc(project['name'])}</h1>
<p class="lede">按场景集中查看显式合成输入的自报证据、状态与冲突；来源标签均为输入自报、未独立核验（provenance_verified=false）。审核决定持久化保存；批准仅记录本地决定，拒绝、延期与解除会真实调用 Learning 治理通道，但都不代表来源真实性已验证。</p>
<div class="small muted">评估时间：<span class="mono">{esc(evaluated_at)}</span> · 当前显示 {len(candidates)} 条候选</div>
{notice_html}{filters_html}
{''.join(scenario_html_parts) if scenario_html_parts else '<p class="empty">该项目尚无场景。</p>'}
{skipped_html}"""
    return page_shell(project["name"], body, app, app.last_profile_enabled if hasattr(app, "last_profile_enabled") else False)


def render_dashboard(app: "ManagementApp", view: dict[str, Any], notice: str | None) -> str:
    cards: list[str] = []
    for project in view["projects"]:
        pid = project["project_id"]
        scenario_count = sum(1 for s in view["scenarios"] if s["project_id"] == pid)
        project_candidates = [c for c in view["candidates"] if c["project_id"] == pid]
        status_counts: dict[str, int] = {}
        for candidate in project_candidates:
            status_counts[candidate["status"]] = status_counts.get(candidate["status"], 0) + 1
        summary = " · ".join(f"{key}:{value}" for key, value in sorted(status_counts.items())) or "暂无候选"
        cards.append(
            f'<a class="card project-card" href="/project?project_id={quote(pid)}">'
            f'<div class="small muted mono">project {esc(pid)}</div>'
            f'<div class="big">{esc(project["name"])}</div>'
            f'<div class="small muted">{scenario_count} 个场景 · {len(project_candidates)} 条候选</div>'
            f'<div class="meta" style="margin-top:10px">{esc(summary)}</div></a>'
        )
    notice_html = f'<div class="notice" role="status">{esc(notice)}</div>' if notice else ""
    body = f"""<h1>项目与场景</h1>
<p class="lede">从显式合成输入的自报标签抽取候选：owner / interactive / 无召回污染等标签仅为输入声明，未独立核验（provenance_verified=false）。不确定内容留在待审核区，不自动晋升为规则。选择项目查看场景、证据、状态解释并完成审核；批准只记录本地决定，不表示来源已获验证。</p>
{notice_html}
<div class="grid">{''.join(cards) if cards else '<p class="empty">尚未导入项目。</p>'}</div>
<h2>下一步</h2>
<div class="card small">默认关闭偏好画像；只有你显式启用、且已批准的明确偏好才会进入画像，可在 <a href="/profile">偏好画像</a> 中查看、纠正或撤回。这些输入标签仅为自报且未独立核验（provenance_verified=false），画像只汇总自报的显式合成材料，不覆盖权威规则。</div>"""
    return page_shell("项目总览", body, app, view["profile_enabled"])


def render_profile(app: "ManagementApp", profile: dict[str, Any], history: list[dict[str, Any]], notice: str | None) -> str:
    enabled = bool(profile["enabled"])
    notice_html = f'<div class="notice" role="status">{esc(notice)}</div>' if notice else ""
    if not enabled:
        disabled_count = profile.get("excluded_counts", {}).get("profile_disabled", 0)
        body = f"""<h1>偏好画像</h1>
<p class="lede">画像默认关闭。它只汇总已批准的明确偏好，仅作参考，不覆盖任何权威规则；这些偏好及其来源标签来自显式合成输入的自报声明，未独立核验（provenance_verified=false）。启用、纠正、单项撤回和整体停用都需要显式操作并保留历史。</p>
{notice_html}
<div class="card"><div class="row between"><h3 style="margin:0">当前状态：关闭（默认）</h3><span class="pill off">未启用</span></div>
<p class="muted">当前有 {disabled_count} 条已批准偏好因画像停用而隐藏；停用状态下不输出任何画像条目。再次显式启用会恢复未被单项撤回的已批准偏好，单项撤回的偏好不会恢复；隐藏或启用都不会把输入自报标签变成已验证事实（provenance_verified=false）。</p>
<form class="actionform" method="post" action="/profile/control">
{csrf_field(app.token)}{hidden_field('action', 'enable')}
<h3>显式启用画像</h3>
<p class="small boundary-inline">画像操作边界：启用后汇总的仍是输入自报的显式合成材料，未独立核验（provenance_verified=false）；仅作本地参考，不覆盖权威规则。</p>
<div class="fields"><div class="field narrow"><label>操作人（必填）</label><input type="text" name="actor" required maxlength="120" value="local-reviewer"></div>
<div class="field"><label>启用原因（必填）</label><input type="text" name="reason" required maxlength="1000" placeholder="例如：显式启用本地偏好画像"></div></div>
<div class="actions"><button type="submit">显式启用画像</button></div></form></div>"""
        return page_shell("偏好画像", body, app, False)

    items_total = sum(len(p["preferences"]) for p in profile["projects"])
    disable_form = f"""<form class="actionform" method="post" action="/profile/control">
{csrf_field(app.token)}{hidden_field('action', 'disable')}
<h3>停用整个画像（可再次启用）</h3>
<p class="small boundary-inline">画像操作边界：停用对象仅是由输入自报的显式合成材料推导出的本地画像；来源标签未独立核验（provenance_verified=false）。停用后立即隐藏全部画像条目，但保留已批准偏好：再次显式启用会恢复未被单项撤回的已批准偏好；只有对单个条目执行“从画像撤回该项”才会持久移除，重新启用也不会恢复。</p>
<div class="fields"><div class="field narrow"><label>操作人（必填）</label><input type="text" name="actor" required maxlength="120" value="local-reviewer"></div>
<div class="field"><label>原因（必填）</label><input type="text" name="reason" required maxlength="1000" placeholder="例如：暂停使用本地偏好画像"></div></div>
<div class="actions"><button type="submit" class="danger">停用整个画像</button></div></form>"""
    project_parts: list[str] = []
    for project in profile["projects"]:
        rules_html = "".join(
            f"<div class='rule'><strong>权威规则 · {esc(rule['rule_id'])}</strong>{esc(rule['statement'])}</div>"
            for rule in project["authoritative_rules"]
        )
        pref_parts: list[str] = []
        for pref in project["preferences"]:
            original = ""
            if pref["corrected"]:
                correction = pref["correction"] or {}
                original = (
                    f"<p class='small muted'>原偏好：{esc(pref['original_statement'])} · 纠正人 "
                    f"{esc(correction.get('actor'))} · {esc(correction.get('recorded_at'))}</p>"
                )
            sources = "".join(
                f"<li><strong>{esc(item['message_id'])}</strong> · {esc(item['ref'])}</li>"
                for item in pref["sources"]
            )
            pref_parts.append(f"""<article class="profile-item">
<div class="meta"><span class="pill approved">已批准明确偏好</span><span class="chip unverified">来源：输入自报 · 未独立核验 · provenance_verified=false</span><span class="chip">非权威 · 不覆盖规则</span>
<span class="chip">主题：{esc(pref['topic'])}</span><span class="chip">场景：{esc(pref['scenario_id'])}</span></div>
<div class="claim">{esc(pref['statement'])}</div>{original}
<p class="small muted">批准人 {esc(pref['approved_by'])} · {esc(pref['approved_at'])} · 来源 {pref['source_count']} 条（synthetic:// 合成输入引用，仅自报声明，未独立核验）</p>
<p class="small boundary-inline">画像条目边界：批准仅表示本地审核决定，不表示输入自报的来源标签已获独立核验（provenance_verified=false）。</p>
<details><summary>来源与纠正/撤回</summary><ul class="evidence">{sources}</ul>
<form class="actionform" method="post" action="/profile/correct">
{csrf_field(app.token)}{hidden_field('candidate_key', pref['candidate_key'])}
<h3>纠正该偏好</h3>
<p class="small boundary-inline">画像操作边界：纠正只修改由输入自报的显式合成材料推导出的本地偏好，来源标签未独立核验（provenance_verified=false）。</p>
<div class="fields"><div class="field"><label>纠正后的偏好内容（必填）</label>
<input type="text" name="claim" required maxlength="500" value="{esc(pref['statement'])}"></div>
<div class="field narrow"><label>操作人（必填）</label><input type="text" name="actor" required maxlength="120" value="local-reviewer"></div>
<div class="field"><label>纠正原因（必填）</label><input type="text" name="reason" required maxlength="1000"></div></div>
<div class="actions"><button type="submit" class="secondary">保存纠正</button></div></form>
<form class="actionform" method="post" action="/profile/withdraw">
{csrf_field(app.token)}{hidden_field('candidate_key', pref['candidate_key'])}
<h3>撤回该偏好（持久生效）</h3>
<p class="small boundary-inline">画像操作边界：撤回只作用于由输入自报的显式合成材料推导出的本地偏好，来源标签未独立核验（provenance_verified=false）。单项撤回会持久移除该偏好，重新启用画像不会恢复该项。</p>
<div class="fields"><div class="field narrow"><label>操作人（必填）</label><input type="text" name="actor" required maxlength="120" value="local-reviewer"></div>
<div class="field"><label>撤回原因（必填）</label><input type="text" name="reason" required maxlength="1000"></div></div>
<div class="actions"><button type="submit" class="danger">从画像撤回该项</button></div></form>
</details></article>""")
        project_parts.append(f"""<section class="scenario">
<h2>{esc(project['name'])} <span class="small muted mono">project {esc(project['project_id'])}</span></h2>
{rules_html}
{''.join(pref_parts) if pref_parts else '<p class="empty">该项目暂无已批准且有效的明确偏好。</p>'}
</section>""")
    excluded_counts = profile.get("excluded_counts", {})
    excluded_rows = "".join(
        f"<tr><td>{esc(key)}</td><td>{esc(value)}</td></tr>"
        for key, value in sorted(excluded_counts.items())
    ) or '<tr><td colspan="2" class="muted">无</td></tr>'
    history_rows = "".join(
        f"<tr><td>{esc(item['seq'])}</td><td>{esc(item['recorded_at'])}</td><td>{esc(item['action'])}</td>"
        f"<td>{esc(item['actor'])}</td><td>{esc(item['reason'])}</td></tr>"
        for item in reversed(history[-8:])
    ) or '<tr><td colspan="5" class="muted">尚无控制历史</td></tr>'
    body = f"""<h1>偏好画像</h1>
<p class="lede">{esc(profile['authority_notice'])}</p>
<p class="small boundary-inline">画像来源边界：以下条目均来自显式合成输入的自报标签与声明，未对归档或 Learning gate 独立核验（provenance_verified=false）；批准与否都不改变这一边界，画像仅作参考、不覆盖权威规则。</p>
{notice_html}
<div class="card"><div class="row between"><div><h3 style="margin:0">当前状态：已显式启用</h3>
<span class="small muted">仅含已批准、未过期、无冲突且未被单项撤回的明确偏好 · 共 {items_total} 条 · 输入来源标签自报且未独立核验（provenance_verified=false）</span></div>
<span class="pill on">已启用</span></div></div>
{disable_form}
{''.join(project_parts)}
<div class="split"><div class="card"><h3>未进入画像的计数</h3>
<table class="counts"><thead><tr><th>原因</th><th>数量</th></tr></thead><tbody>{excluded_rows}</tbody></table></div>
<div class="card"><h3>最近控制历史</h3><table class="counts"><thead><tr><th>#</th><th>时间</th><th>动作</th><th>操作人</th><th>原因</th></tr></thead>
<tbody>{history_rows}</tbody></table></div></div>"""
    return page_shell("偏好画像", body, app, True)


class ManagementApp:
    def __init__(
        self,
        *,
        state_dir: str,
        learning_root: str,
        learning_bin: str | None,
        now: str | None,
    ) -> None:
        self.state_dir, self.learning_root = engine.validate_roots(
            state_dir, learning_root, must_exist_state=True
        )
        self.learning_bin = engine.resolve_learning_bin(learning_bin)
        self.fixed_now = engine.now_utc(now) if now is not None else None
        self.token = secrets.token_urlsafe(32)
        self.lock = threading.RLock()
        self.port = 0
        self.last_profile_enabled = False

    def now(self) -> datetime:
        return self.fixed_now if self.fixed_now is not None else datetime.now(timezone.utc)

    def allowed_hosts(self) -> set[str]:
        return {f"127.0.0.1:{self.port}", f"localhost:{self.port}"}

    def allowed_origins(self) -> set[str]:
        return {f"http://127.0.0.1:{self.port}", f"http://localhost:{self.port}"}

    def dashboard(self, notice: str | None = None) -> str:
        with self.lock:
            view, _, _, _ = engine.current_view(
                self.state_dir, self.learning_root, self.learning_bin, self.now()
            )
            self.last_profile_enabled = view["profile_enabled"]
            return render_dashboard(self, view, notice)

    def project_page(self, project_id: str, filters: dict[str, str], notice: str | None) -> str:
        if not project_id:
            raise engine.ToolError("INVALID_USAGE", "project_id is required", http_status=400)
        if len(project_id) > 64:
            raise engine.ToolError("INVALID_USAGE", "project_id is too long", http_status=400)
        with self.lock:
            view, state, _, _ = engine.current_view(
                self.state_dir, self.learning_root, self.learning_bin, self.now()
            )
            self.last_profile_enabled = view["profile_enabled"]
            project = next((p for p in state["projects"] if p["project_id"] == project_id), None)
            if project is None:
                raise engine.ToolError("PROJECT_NOT_FOUND", f"unknown project {project_id!r}", exit_code=3, http_status=404)
            scenarios = [s for s in state["scenarios"] if s["project_id"] == project_id]
            rules = [r for r in state["rules"] if r["project_id"] == project_id]
            candidates = engine.filter_candidates(
                view["candidates"], project_id=project_id,
                status=filters.get("status") or None,
                source=filters.get("source") or None,
                conflict=filters.get("conflict") or None,
            )
            skipped = [item for item in view["skipped"] if item["project_id"] == project_id]
            return render_project(
                self, project, scenarios, candidates, rules, skipped,
                filters, notice, view["evaluated_at"],
            )

    def profile_page(self, notice: str | None = None) -> str:
        with self.lock:
            view, state, _, controls = engine.current_view(
                self.state_dir, self.learning_root, self.learning_bin, self.now()
            )
            profile = engine.build_profile(view, state, controls, self.now())
            self.last_profile_enabled = bool(profile["enabled"])
            return render_profile(self, profile, controls["history"], notice)


class UIServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address: tuple[str, int], app: ManagementApp) -> None:
        self.app = app
        super().__init__(address, Handler)


class Handler(BaseHTTPRequestHandler):
    server_version = "SuiteRecallLocalUI/1"
    protocol_version = "HTTP/1.1"

    @property
    def app(self) -> ManagementApp:
        return self.server.app  # type: ignore[attr-defined]

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        # Never log paths, forms, claims, tokens or cookies.
        return

    def _security_headers(self) -> list[tuple[str, str]]:
        return [
            ("Content-Type", "text/html; charset=utf-8"),
            ("Cache-Control", "no-store"),
            ("Pragma", "no-cache"),
            ("X-Content-Type-Options", "nosniff"),
            ("X-Frame-Options", "DENY"),
            # same-origin keeps Referer off cross-origin requests without the
            # Chromium no-referrer quirk that serializes Origin as "null" on
            # same-origin form POSTs.
            ("Referrer-Policy", "same-origin"),
            ("Content-Security-Policy",
             "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; "
             "frame-ancestors 'none'; base-uri 'none'"),
            ("Cross-Origin-Resource-Policy", "same-origin"),
        ]

    def _send_html(
        self, status: int, body: str, *, set_cookie: bool = False,
        extra_headers: list[tuple[str, str]] | None = None,
    ) -> None:
        data = body.encode("utf-8")
        self.send_response(status)
        for key, value in self._security_headers():
            self.send_header(key, value)
        if set_cookie:
            self.send_header(
                "Set-Cookie",
                f"sr_session={self.app.token}; Path=/; HttpOnly; SameSite=Strict",
            )
        for key, value in extra_headers or []:
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def _redirect(self, location: str) -> None:
        self.send_response(303)
        self.send_header("Location", location)
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def _host_ok(self) -> bool:
        return self.headers.get("Host", "") in self.app.allowed_hosts()

    def _origin_ok(self) -> bool:
        origin = self.headers.get("Origin")
        if origin is None:
            return True
        host = self.headers.get("Host", "")
        return (
            origin in self.app.allowed_origins()
            and origin == f"http://{host}"
        )

    def _cookie_token(self) -> str:
        raw = self.headers.get("Cookie", "")
        jar = http.cookies.SimpleCookie()
        try:
            jar.load(raw)
        except http.cookies.CookieError:
            return ""
        morsel = jar.get("sr_session")
        return morsel.value if morsel else ""

    def _request_error(self, exc: engine.ToolError) -> None:
        self.close_connection = True
        self._send_html(
            exc.http_status,
            page_shell(
                "请求失败",
                error_body(exc.code, exc.message),
                self.app,
                getattr(self.app, "last_profile_enabled", False),
            ),
        )

    def _unexpected_error(self, exc: Exception) -> None:
        self._request_error(engine.ToolError(
            "INTERNAL_ERROR", f"{type(exc).__name__}: {exc}",
            exit_code=3, http_status=500,
        ))

    def do_GET(self) -> None:  # noqa: N802
        try:
            if not self._host_ok():
                self._send_html(403, page_shell(
                    "拒绝访问", error_body("HOST_REJECTED", "请求 Host 不是回环本地界面地址。"),
                    self.app, False,
                ))
                return
            parts = urlsplit(self.path)
            params = parse_qs(parts.query, keep_blank_values=True, max_num_fields=50)
            notice_code = (params.get("notice") or [""])[-1]
            notice = NOTICE_TEXT.get(notice_code)
            set_cookie = not hmac.compare_digest(self._cookie_token(), self.app.token)
            if parts.path == "/":
                body = self.app.dashboard(notice)
            elif parts.path == "/project":
                filters = {
                    "status": (params.get("status") or [""])[-1][:64],
                    "conflict": (params.get("conflict") or [""])[-1][:64],
                    "source": (params.get("source") or [""])[-1][:200],
                }
                body = self.app.project_page(
                    (params.get("project_id") or [""])[-1], filters, notice
                )
            elif parts.path == "/profile":
                body = self.app.profile_page(notice)
            else:
                self._send_html(404, page_shell(
                    "未找到", error_body("NOT_FOUND", "没有这个本地页面。"), self.app, False
                ))
                return
            self._send_html(200, body, set_cookie=set_cookie)
        except engine.ToolError as exc:
            self._request_error(exc)
        except Exception as exc:  # noqa: BLE001
            self._unexpected_error(exc)

    def _read_form(self) -> dict[str, str]:
        content_type = self.headers.get("Content-Type", "").split(";")[0].strip().lower()
        if content_type != "application/x-www-form-urlencoded":
            raise engine.ToolError("INVALID_FORM", "expected application/x-www-form-urlencoded", http_status=415)
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError as exc:
            raise engine.ToolError("INVALID_FORM", "invalid Content-Length", http_status=400) from exc
        if length < 0:
            raise engine.ToolError("INVALID_FORM", "negative Content-Length", http_status=400)
        if length > 65536:
            raise engine.ToolError("FORM_TOO_LARGE", "form body exceeds 64 KiB", http_status=413)
        raw = self.rfile.read(length)
        try:
            text = raw.decode("utf-8")
            parsed = parse_qs(text, keep_blank_values=True, strict_parsing=False, max_num_fields=100)
        except (UnicodeDecodeError, ValueError) as exc:
            raise engine.ToolError("INVALID_FORM", "form body is not valid UTF-8 urlencoded data", http_status=400) from exc
        return {key: values[-1] for key, values in parsed.items()}

    def _check_csrf(self, form: dict[str, str]) -> None:
        cookie_ok = hmac.compare_digest(self._cookie_token(), self.app.token)
        form_ok = hmac.compare_digest(form.get("csrf", ""), self.app.token)
        if not (cookie_ok and form_ok):
            raise engine.ToolError(
                "CSRF_FAILED", "missing or invalid local session/CSRF token", http_status=403
            )

    def _ui_actor(self, raw: str) -> str:
        actor = engine.require_text(raw, "actor", 100, code="INVALID_ACTOR")
        return actor if actor.startswith("local-ui:") else "local-ui:" + actor

    def do_POST(self) -> None:  # noqa: N802
        try:
            if not self._host_ok():
                self._request_error(engine.ToolError(
                    "HOST_REJECTED", "request Host is not the loopback UI", http_status=403
                ))
                return
            if not self._origin_ok():
                self._request_error(engine.ToolError(
                    "ORIGIN_REJECTED", "cross-origin POST is refused", http_status=403
                ))
                return
            form = self._read_form()
            self._check_csrf(form)
            path = urlsplit(self.path).path
            # Serialize state-changing actions with page/view reads so two local
            # forms cannot lose an append-only ledger/profile-control update.
            with self.app.lock:
                if path == "/review":
                    if not form.get("reviewer", "").strip():
                        raise engine.ToolError("INVALID_ACTOR", "reviewer is required", http_status=400)
                    result = engine.review_candidate(
                        self.app.state_dir, self.app.learning_root, self.app.learning_bin,
                        candidate_id=form.get("candidate_key", ""),
                        action=form.get("action", ""),
                        actor=self._ui_actor(form.get("reviewer", "")),
                        reason=form.get("reason", ""),
                        counterexample=form.get("counterexample", ""),
                        owner=form.get("owner", ""),
                        trigger=form.get("trigger", ""),
                        now=self.app.now(),
                    )
                    project_id = result["candidate"]["project_id"]
                    self._redirect(
                        "/project?" + urlencode({
                            "project_id": project_id,
                            "notice": "review_" + result["action"],
                        })
                    )
                elif path == "/profile/control":
                    action = form.get("action", "")
                    if action not in {"enable", "disable"}:
                        raise engine.ToolError("INVALID_USAGE", "unknown profile control action", http_status=400)
                    engine.profile_control(
                        self.app.state_dir, self.app.learning_root, self.app.learning_bin,
                        action=action, actor=self._ui_actor(form.get("actor", "")),
                        reason=form.get("reason", ""), now=self.app.now(),
                    )
                    self._redirect("/profile?" + urlencode({"notice": "profile_" + action}))
                elif path == "/profile/correct":
                    engine.correct_profile_item(
                        self.app.state_dir, self.app.learning_root, self.app.learning_bin,
                        candidate_id=form.get("candidate_key", ""), claim=form.get("claim", ""),
                        actor=self._ui_actor(form.get("actor", "")), reason=form.get("reason", ""),
                        now=self.app.now(),
                    )
                    self._redirect("/profile?" + urlencode({"notice": "profile_corrected"}))
                elif path == "/profile/withdraw":
                    engine.withdraw_profile_item(
                        self.app.state_dir, self.app.learning_root, self.app.learning_bin,
                        candidate_id=form.get("candidate_key", ""), actor=self._ui_actor(form.get("actor", "")),
                        reason=form.get("reason", ""), now=self.app.now(),
                    )
                    self._redirect("/profile?" + urlencode({"notice": "profile_item_withdrawn"}))
                else:
                    self._request_error(engine.ToolError(
                        "NOT_FOUND", "unknown action endpoint", http_status=404
                    ))
        except engine.ToolError as exc:
            self._request_error(exc)
        except Exception as exc:  # noqa: BLE001
            self._unexpected_error(exc)


def serve(
    *,
    state_dir: str,
    learning_root: str,
    learning_bin: str | None = None,
    port: int = 0,
    now: str | None = None,
) -> None:
    app = ManagementApp(
        state_dir=state_dir, learning_root=learning_root,
        learning_bin=learning_bin, now=now,
    )
    server = UIServer(("127.0.0.1", port), app)
    try:
        app.port = int(server.server_address[1])
        url = f"http://127.0.0.1:{app.port}/"
        print(f"SUITE_RECALL_URL={url}", flush=True)
        server.serve_forever(poll_interval=0.2)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
