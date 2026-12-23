export function errorMessage(error: unknown, fallback = "request failed"): string {
  if (error instanceof Error && error.message) return error.message;
  if (typeof error === "string" && error) return error;
  return fallback;
}

/// Like `errorMessage`, but drops the "409 Conflict: " status prefix the API
/// client adds, leaving just the server's explanation for showing to people.
export function apiErrorDetail(error: unknown, fallback = "request failed"): string {
  const message = errorMessage(error, fallback);
  const match = /^\d{3} [^:]*: ([\s\S]+)$/.exec(message);
  return match ? match[1].trim() : message;
}
