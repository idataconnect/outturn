import { api } from './api'
import type { FieldMoney } from './money'

/**
 * Something waiting for a person to do something about it.
 *
 * See `docs/action-queue.md`. Distinct from the event feed: an event stays true
 * for ever and is read or unread, while an item here is open until it is
 * settled and leaves the queue when a colleague answers it rather than when the
 * reader has looked at it.
 */
export type ActionItem = {
  id: string
  /** Which workspace it belongs to. Shown per row, because the queue spans
   *  every workspace the reader has a role in. */
  workspace_id: string
  /** What kind of thing is waiting. An approval is `approval.<act>`,
   *  built by the server from what it is asking about. */
  kind: string
  /** The event that produced it, where one did. */
  event_id: string | null
  /** Everything the row renders without a second fetch. Deliberately free
   *  form, and deliberately only what every target may see: the queue applies
   *  no agent narrowing, so what an agent said belongs behind `event_id`. */
  payload: Record<string, unknown>
  state: 'pending' | 'resolved' | 'cancelled' | 'expired'
  created_at: string
  expires_at: string | null
}

/**
 * What is waiting on whoever is asking, across every workspace they belong to.
 *
 * Global rather than per-workspace: the workspace somebody is *not* looking at
 * is exactly where an unseen decision sits. The server derives which workspaces
 * those are from the reader's own role grants, so there is nothing to pass.
 *
 * `wait` parks the request until something concerning them lands, and returns
 * the queue as it stands either way -- the queue is a set, so a timeout still
 * has a current answer worth returning.
 */
export function listActionItems(options: { wait?: boolean; signal?: AbortSignal } = {}) {
  const query = options.wait ? '?wait=true' : ''
  return api<{ items: ActionItem[] }>(`/v1/action-items${query}`, {
    signal: options.signal,
  })
}

/** How many are waiting, for the badge. `capped` means render "99+". */
export function countActionItems() {
  return api<{ count: number; capped: boolean }>('/v1/action-items/count')
}

/**
 * Answers an approval: yes lets the held turn go on, no leaves it paused.
 *
 * Only the instance shown is approved: there is no wider extent to offer, so
 * nothing but the answer is sent. See `docs/approvals.md`.
 */
/**
 * What a follow-up is about, from its payload: a held request that was approved
 * and then could not be sent (`unsent`), or was sent with no answer back, so
 * whether it happened is not known (`unknown`). `null` for an ordinary approval.
 *
 * A yes to a follow-up sends the request again rather than approving it, so the
 * two are told apart wherever an approval is answered. See `docs/approvals.md`.
 */
export type FollowUp = 'unsent' | 'unknown'

/** One field an approval binds, and the value the request gave it. */
export type Bound = { field: string; value: unknown }

/** Another request held under the same approval, as the API describes it in
 *  the item's `also`: every gated call a turn makes is answered together. */
export type AlsoRequest = {
  method?: string | null
  host?: string | null
  path?: string | null
  binds?: Bound[] | null
  money?: FieldMoney | null
}

/** Every request an approval covers, in the order they were made: the first is
 *  described by the item itself, the rest by its `also`. */
export function requestsOf(item: ActionItem): AlsoRequest[] {
  const also = item.payload.also
  return [item.payload as AlsoRequest, ...(Array.isArray(also) ? (also as AlsoRequest[]) : [])]
}

export function followUpOf(item: ActionItem): FollowUp | null {
  const f = item.payload.followup
  return f === 'unsent' || f === 'unknown' ? f : null
}

/** Sends a held request again, from its follow-up. */
export function resendFollowUp(itemId: string) {
  return api<{ resumed: number }>(`/v1/approvals/${itemId}/resend`, { method: 'POST' })
}

/** Settles a follow-up with nothing more sent: the person says it is done. */
export function markFollowUpDone(itemId: string) {
  return api<{ resumed: number }>(`/v1/approvals/${itemId}/done`, { method: 'POST' })
}

export function answerApproval(
  itemId: string,
  /** `requests` is how many the person was shown. The API refuses an answer to
   *  a different number than the approval covers. */
  input: { approved: boolean; note?: string; requests?: number },
) {
  return api<{ resumed: number }>(`/v1/approvals/${itemId}/answer`, {
    method: 'POST',
    body: JSON.stringify({
      approved: input.approved,
      note: input.note,
      requests: input.requests,
    }),
  })
}
