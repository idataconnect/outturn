/**
 * The request a held call was, as "POST /charges on pay.example.com", read out
 * of the refusal the tool returned. A skill's tool echoes the method and URL as
 * fields; a fetch says it in the sentence. Null where neither is there, and the
 * card says only that it is waiting.
 */
export function heldRequest(details: string): string | null {
  const described = (method: string, path: string, host: string) =>
    `${method.toUpperCase()} ${path} on ${host}`
  let text = details
  try {
    const parsed: unknown = JSON.parse(details)
    if (typeof parsed === 'object' && parsed !== null) {
      const { method, url, error, Error: capital } = parsed as Record<string, unknown>
      if (typeof method === 'string' && typeof url === 'string') {
        try {
          const u = new URL(url)
          return described(method, decodeURIComponent(u.pathname), u.hostname)
        } catch {
          // Not a URL: fall through to the sentence.
        }
      }
      const message = typeof error === 'string' ? error : capital
      if (typeof message === 'string') text = message
    }
  } catch {
    // Not JSON: it is the sentence.
  }
  const said = /go out: (\S+) (\S+) on (\S+) requires/.exec(text)
  if (!said) return null
  let path = said[2]
  try {
    path = decodeURIComponent(path)
  } catch {
    // Left as written.
  }
  return described(said[1], path, said[3])
}

/** What a person decided about a held call, where somebody has. */
export type HeldAnswer = { approved: boolean; by?: string | null }
