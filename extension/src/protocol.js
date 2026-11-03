// Only synthetic data may cross the isolated P0 native messaging channel.
export const HOST = "com.oddlydownloader.p0_probe";
export const PORT = "od-p0-probe";
export const VERSION = 1;
export const MAX_INBOUND = 16 * 1024 * 1024;
export const MAX_OUTBOUND = 1024 * 1024;
export const MAX_PAYLOAD = MAX_INBOUND - 256;

const errorCodes = new Set([
  "invalid_message", "invalid_id", "unsupported_version", "synthetic_payload_only",
  "reply_too_large", "reply_too_small",
]);

function validId(id) {
  return typeof id === "string" && /^[A-Za-z0-9_-]{1,64}$/.test(id);
}

function integer(value, maximum) {
  return Number.isSafeInteger(value) && value >= 0 && value <= maximum;
}

export function allowedSender(sender, runtime) {
  return sender?.id === runtime.id && sender?.url === runtime.getURL("probe.html");
}

export function makeNativeRequest(message) {
  if (!message || message.v !== VERSION || !validId(message.id)) {
    throw new Error("invalid_message");
  }
  const keys = message.type === "probe"
    ? ["v", "id", "type", "payload_bytes", "reply_bytes"]
    : ["v", "id", "type"];
  if (Object.keys(message).some((key) => !keys.includes(key))) {
    throw new Error("invalid_message");
  }
  const request = { v: VERSION, id: message.id, type: message.type };
  if (["hello", "ping", "launch_probe"].includes(message.type)) return request;
  if (message.type !== "probe" || !integer(message.payload_bytes, MAX_PAYLOAD)
      || !integer(message.reply_bytes, MAX_OUTBOUND + 1)) {
    throw new Error("invalid_message");
  }
  request.payload = "x".repeat(message.payload_bytes);
  request.reply_bytes = message.reply_bytes;
  return request;
}

export function summarizeReply(reply, request) {
  if (!reply || reply.v !== VERSION || reply.id !== request.id) {
    throw new Error("invalid_response");
  }
  const responseBytes = new TextEncoder().encode(JSON.stringify(reply)).length;
  if (responseBytes > MAX_OUTBOUND) throw new Error("invalid_response");
  if (reply.type === "error") {
    if (!errorCodes.has(reply.code)) throw new Error("invalid_response");
    return { v: VERSION, id: reply.id, type: "error", code: reply.code, response_bytes: responseBytes };
  }
  const expectedType = request.type === "ping" ? "pong" : request.type;
  if (reply.type !== expectedType || !Number.isSafeInteger(reply.host_pid) || reply.host_pid <= 0) {
    throw new Error("invalid_response");
  }
  const summary = {
    v: VERSION, id: reply.id, type: reply.type, host_pid: reply.host_pid, response_bytes: responseBytes,
  };
  if (reply.type === "hello") {
    if (reply.host !== HOST || reply.max_inbound !== MAX_INBOUND || reply.max_outbound !== MAX_OUTBOUND) {
      throw new Error("invalid_response");
    }
    summary.max_inbound = reply.max_inbound;
    summary.max_outbound = reply.max_outbound;
  }
  if (reply.type === "probe") {
    if (!integer(reply.received_bytes, MAX_PAYLOAD) || reply.received_bytes !== request.payload_bytes
        || typeof reply.payload !== "string" || !/^x*$/.test(reply.payload)
        || (request.reply_bytes > 0 && responseBytes !== request.reply_bytes)) {
      throw new Error("invalid_response");
    }
    summary.received_bytes = reply.received_bytes;
    summary.reply_payload_bytes = reply.payload.length;
  }
  if (reply.type === "launch_probe") {
    if (typeof reply.ready !== "boolean") throw new Error("invalid_response");
    summary.ready = reply.ready;
  }
  return summary;
}
