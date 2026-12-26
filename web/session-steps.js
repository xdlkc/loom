function extractReadablePayload(v) {
  if (!v) return '';
  const m = v.message || v;
  if (typeof m.content === 'string') return m.content;
  if (typeof v.text === 'string') return v.text;
  const parts = m.content || m.parts || v.parts;
  if (Array.isArray(parts)) {
    return parts
      .map((p) => {
        if (p == null) return '';
        if (typeof p === 'string') return p;
        if (p.type === 'text') return p.text || '';
        if (p.type === 'thinking' || p.type === 'reasoning') {
          return '【思考】\n' + (p.thinking || p.text || '');
        }
        if (p.type === 'tool' && p.state) {
          const s = p.state;
          const out = Array.isArray(s.content)
            ? s.content.map((x) => x?.text || JSON.stringify(x)).join('\n')
            : typeof s.content === 'string'
              ? s.content
              : JSON.stringify(s.content ?? s.error ?? null, null, 2);
          return `【工具 ${p.name || ''} · ${s.status || ''}】\n输入:\n${JSON.stringify(s.input ?? {}, null, 2)}\n结果:\n${out}`;
        }
        if (['tool_use', 'toolCall', 'tool', 'tool-call'].includes(p.type)) {
          return `【调用工具 ${p.name || p.toolName || p.tool || ''}】\n${JSON.stringify(
            p.input || p.arguments || p.state || p,
            null,
            2,
          )}`;
        }
        if (['tool_result', 'toolResult', 'tool-result'].includes(p.type)) {
          return `【工具返回】\n${JSON.stringify(p.content ?? p.output ?? p, null, 2)}`;
        }
        return JSON.stringify(p, null, 2);
      })
      .filter(Boolean)
      .join('\n\n');
  }
  return JSON.stringify(v, null, 2);
}

export function buildSessionSteps(detail, num = String) {
  const events = detail.events || [];
  const requests = detail.requests || [];
  const reqByResp = new Map();
  // Do not guess links by arrival order. A duplicate response ID is ambiguous.
  for (const r of requests) {
    if (r.response_id) reqByResp.set(r.response_id, reqByResp.has(r.response_id) ? null : r);
  }

  if (!events.length && !detail.total_events && requests.length) {
    return requests.map((r, i) => ({
      index: i + 1,
      kind: 'model',
      title: `网关请求 · ${r.model || r.id}`,
      role: 'gateway',
      timestamp: r.started,
      status: r.status,
      model: r.model || '未识别模型',
      text: `输入 ${num(r.input)} / 输出 ${num(r.output)} / 缓存读 ${num(r.cache_read)} Tokens`,
      requestId: r.id,
      linkedRequest: r,
      raw: r,
    }));
  }

  return events.map((e, i) => {
    const p = e.payload || {};
    const role = p.message?.role || p.role || e.kind || 'event';
    const text = extractReadablePayload(p);
    const parts = p.message?.content || p.message?.parts || p.parts || [];
    const hasTool =
      e.kind?.includes('tool') ||
      role === 'toolResult' ||
      (Array.isArray(parts) &&
        parts.some((x) =>
          ['tool_use', 'toolCall', 'tool', 'tool-call', 'tool_result', 'toolResult', 'tool-result'].includes(
            x?.type,
          ),
        ));
    const linkedRequest = role === 'assistant' || e.kind === 'assistant'
      ? reqByResp.get(e.response_id) ?? null
      : null;
    const title =
      role === 'user'
        ? '用户输入'
        : hasTool
          ? `工具交互 (${role})`
          : role === 'assistant'
            ? `模型响应${linkedRequest?.model ? ' · ' + linkedRequest.model : ''}`
            : `事件 · ${e.kind}`;

    return {
      index: (detail.offset ?? 0) + i + 1,
      kind: hasTool ? 'tool' : role === 'user' ? 'user' : 'model',
      title,
      role,
      timestamp: e.timestamp,
      status: e.kind === 'import_error' ? 'failed' : linkedRequest?.status || 'success',
      model: linkedRequest?.model || null,
      text,
      requestId: linkedRequest?.id || null,
      linkedRequest,
      raw: e,
    };
  });
}
