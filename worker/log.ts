export function logEvent(event: string, fields: Record<string, unknown>): void {
  // eslint-disable-next-line no-console -- Workers structured operational event.
  console.log(JSON.stringify({ event, ...fields }));
}

export function safeError(error: unknown): string {
  if (!(error instanceof Error)) return "unknown lifecycle error";
  return error.message.replaceAll(/(Bearer|token|key)\s+[^\s]+/gi, "$1 [redacted]");
}
