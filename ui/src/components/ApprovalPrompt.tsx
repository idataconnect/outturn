import { useEffect, useState } from 'react'
import { ShieldQuestion } from 'lucide-react'

import {
  answerApproval,
  markFollowUpDone,
  resendFollowUp,
  type AlsoRequest,
  type Bound,
  type FollowUp,
} from '../lib/actions'
import {
  OFFER_AFTER,
  answeredCount,
  approvedAmounts,
  countOf,
  kindOf,
} from '../lib/autoApproval'
import { ruleLink } from '../lib/approvalRules'
import { show, type FieldMoney, type Risk } from '../lib/money'
import { ApiError } from '../lib/api'
import { useHasAuthority } from '../lib/session'
import RiskBadge from './RiskBadge'

/**
 * An approval, answered where it was raised.
 *
 * The queue is the place every pending decision can be found, across every
 * workspace somebody belongs to. This is the other half: the person who was
 * talking to the agent when it stopped is usually the person who can let it
 * carry on, and sending them to a different screen to do it loses the thread of
 * what they were doing.
 *
 * Shown only when the held event named one, so a conversation paused by a spend
 * cap or an operator gets nothing here -- neither is answerable, and offering a
 * button that cannot work is worse than offering none.
 *
 * Shown only to somebody who may answer, which the caller decides from the
 * authorities their session already carries. Rendering it for everyone was
 * tried: a clerk watching their own conversation was offered Approve and told
 * 403 by the API, which is an invitation to do something they cannot. The API
 * check stays where it is -- this narrows what is offered, never what is
 * allowed.
 */
/** What the prompt offers after a few approvals of one act: what was approved,
 *  and where a policy for it is set. */
type Offer = { money: boolean; said: string; action: string; href: string }

export type { AlsoRequest, Bound } from '../lib/actions'

/** A bound value as text: missing said so, anything structured as JSON. */
function shown(value: unknown): string {
  if (value === null || value === undefined) return 'missing'
  if (typeof value === 'string') return value
  if (typeof value === 'number' || typeof value === 'boolean') return String(value)
  return JSON.stringify(value)
}

/** Rows of plain cells -- a spreadsheet write's `values` -- or null for any
 *  other shape, which is shown as JSON. A table, because a row is checked
 *  cell by cell and a line of JSON makes that the approver's job. */
function rows(value: unknown): (string | number | boolean | null)[][] | null {
  if (!Array.isArray(value) || value.length === 0) return null
  const plain = (c: unknown) =>
    c === null || ['string', 'number', 'boolean'].includes(typeof c)
  return value.every((r) => Array.isArray(r) && r.every(plain))
    ? (value as (string | number | boolean | null)[][])
    : null
}

/** The fields one request binds, each with the value it carries. */
function BoundFields({
  binds,
  money,
}: {
  binds?: Bound[] | null
  money?: FieldMoney | null
}) {
  if (!binds || binds.length === 0) return null
  return (
    <dl className="mt-2 grid grid-cols-[auto_1fr] gap-x-3 gap-y-0.5 text-xs">
      {binds.map(({ field, value }) => (
        <div key={field} className="contents">
          <dt className="font-mono text-surface-600 dark:text-surface-400">{field}</dt>
          <dd
            className={`font-mono break-all ${
              value === null || value === undefined
                ? 'text-red-700 dark:text-red-400'
                : 'text-surface-900 dark:text-surface-100'
            }`}
          >
            {rows(value) ? (
              <table className="border-collapse">
                <tbody>
                  {rows(value)!.map((row, i) => (
                    <tr key={i}>
                      {row.map((cell, j) => (
                        <td
                          key={j}
                          className="border border-surface-300 dark:border-surface-700 px-1.5 py-0.5"
                        >
                          {cell === null ? '' : String(cell)}
                        </td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              shown(value)
            )}
            {money?.field === field && (
              <span className="font-sans text-surface-600 dark:text-surface-400">
                {' '}
                ({show(money)})
              </span>
            )}
          </dd>
        </div>
      ))}
    </dl>
  )
}

/**
 * What the prompt is asking. A follow-up's request was already approved, so it
 * says what became of it: a yes there sends it again, and for one whose outcome
 * is not known that may be a second time.
 */
function heading(followup: FollowUp | null, requires: string | null | undefined): string {
  const what = requires ?? 'request'
  switch (followup) {
    case 'unknown':
      return `The approved ${what} was sent but no answer came back, so whether it happened is not known`
    case 'unsent':
      return `The ${what} was approved but could not be sent`
    default:
      return requires ? `This needs approval: ${requires}` : 'This needs approval'
  }
}

export default function ApprovalPrompt({
  approval,
  onAnswered,
}: {
  approval: {
    item_id: string
    requires?: string | null
    reason?: string | null
    /** What is being approved: each field the grant is keyed on, with this
     *  request's value. */
    binds?: Bound[] | null
    /** Set when this asks what to do about an approved request that did not
     *  go, rather than whether to approve one. */
    followup?: FollowUp | null
    /** What the request's risk worked out to. */
    risk?: Risk | null
    /** Its amount as money, where the request carried one to trust, with the
     *  bound field it was read from. */
    money?: FieldMoney | null
    /** The first request's method, host and path, shown where there are
     *  several. */
    method?: string | null
    host?: string | null
    path?: string | null
    /** The other requests the same turn made, approved or declined with this
     *  one. */
    also?: AlsoRequest[] | null
    /** The turn that raised it is still running, so more requests may yet
     *  join it and it cannot be answered. */
    gathering?: boolean | null
  }
  onAnswered: () => void
}) {
  const also = approval.also ?? []
  const first: AlsoRequest = {
    method: approval.method,
    host: approval.host,
    path: approval.path,
    binds: approval.binds,
    money: approval.money,
  }
  const [busy, setBusy] = useState(false)
  const [failed, setFailed] = useState<string | null>(null)
  // Answered too early: the API said the turn was still running. Shown as
  // waiting, like `gathering`, until the caller hands over a fresh read of the
  // approval -- a new object, which the inbox makes when the turn parks.
  const [early, setEarly] = useState(false)
  useEffect(() => setEarly(false), [approval])
  const waiting = approval.gathering === true || early

  // A workspace that keeps saying yes to the same act is offered a policy for
  // it -- a link, never a box ticked on the way past, since a policy is its own
  // decision with its own page. Only to somebody who could set one: the count
  // is asked for only then, and the API says again whether they may.
  const delegates = useHasAuthority('approvals:delegate')
  const answers = useHasAuthority('approvals:answer')
  const mayDelegate = delegates && answers
  const [offer, setOffer] = useState<Offer | null>(null)
  const requires = approval.requires
  const followup = approval.followup ?? null
  const currency = approval.money?.currency ?? null
  useEffect(() => {
    // Never on a follow-up: what to do about a request that did not go is no
    // moment to suggest letting more of them go unasked.
    if (!mayDelegate || !requires || followup) return
    let stale = false
    void (async () => {
      // Where the act moves money, the offer is drawn from what was approved:
      // how many, the largest, and the figure to start the one line from. In
      // this request's currency where it has one, else the one most approved.
      const amounts = await approvedAmounts(requires).catch(() => null)
      const inCurrency = amounts?.currencies.find((c) => c.currency === currency)
      const most = [...(amounts?.currencies ?? [])].sort((a, b) => b.approved - a.approved)[0]
      const chosen = inCurrency ?? most
      if (amounts?.may_delegate && chosen && chosen.approved >= OFFER_AFTER) {
        if (!stale) {
          setOffer({
            money: true,
            said: `${countOf(chosen.approved, requires)} approved in the last ${amounts.days} days, all under ${show(chosen.all_under)}.`,
            action: `Approve ${kindOf(requires).replace(/^./, (c) => c.toLowerCase())} under ${show(chosen.suggested_low)} automatically`,
            href: ruleLink(requires, chosen.suggested_low),
          })
        }
        return
      }
      // Otherwise the count alone.
      const n = await answeredCount(requires).catch(() => null)
      if (!stale && n?.may_delegate && n.approved >= OFFER_AFTER) {
        setOffer({
          money: false,
          said: 'this workspace has approved it several times before',
          action: `Rules for “${requires}”`,
          href: ruleLink(requires),
        })
      }
    })()
    return () => {
      stale = true
    }
  }, [mayDelegate, requires, followup, currency])

  async function answer(approved: boolean) {
    setBusy(true)
    setFailed(null)
    try {
      if (followup) {
        await (approved ? resendFollowUp : markFollowUpDone)(approval.item_id)
      } else {
        await answerApproval(approval.item_id, { approved, requests: also.length + 1 })
      }
      onAnswered()
    } catch (e) {
      setBusy(false)
      // Not a failure: the agent has not finished the step, and more requests
      // may join. The question is offered again once the inbox reads it as
      // complete; the click is not repeated for them, since what they would
      // approve may have grown.
      if (e instanceof ApiError && e.code === 'too_early') {
        setEarly(true)
        return
      }
      // Left on screen rather than swallowed: the turn is still held, and a
      // button that appeared to do nothing is how somebody concludes the
      // conversation is broken.
      setFailed(e instanceof Error ? e.message : 'that could not be sent')
    }
  }

  return (
    <div className="my-3 rounded-md border border-amber-300 bg-amber-50 p-3 dark:border-amber-700/60 dark:bg-surface-800">
      <div className="flex items-start gap-3">
        <ShieldQuestion
          size={16}
          aria-hidden
          className="mt-0.5 shrink-0 text-amber-600 dark:text-amber-400"
        />
        <div className="min-w-0 flex-1">
          <p className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm text-surface-900 dark:text-surface-100">
            <span className="font-medium">{heading(followup, approval.requires)}</span>
            {approval.risk && <RiskBadge risk={approval.risk} />}
          </p>
          {approval.money && also.length === 0 && (
            <p className="mt-1 text-base font-semibold text-surface-900 dark:text-surface-100">
              {show(approval.money)}
            </p>
          )}
          {also.length > 0 ? (
            // The reason names the first request alone, so a set says what it
            // is instead.
            <p className="mt-0.5 text-xs text-surface-700 dark:text-surface-300">
              {also.length === 1 ? 'Two' : also.length + 1} requests, approved or declined together
              and sent in this order.
            </p>
          ) : (
            approval.reason && (
              <p className="mt-0.5 text-xs text-surface-700 dark:text-surface-300">
                {approval.reason}
              </p>
            )
          )}

          {/* The values themselves, exactly as the request carries them. A yes
              is a yes to these -- the grant is keyed on them -- so they are
              shown as they are rather than as this page guesses they mean: it
              cannot know that a field is pence, and a rounded or converted
              figure would be approving something the request does not say.
              Where the operator declared the field an amount, the API says so
              and gives it as money, shown beside the number it came from. */}
          {also.length === 0 ? (
            <BoundFields binds={approval.binds} money={approval.money} />
          ) : (
            // A set: every request the turn made, in the order it made them,
            // each with what it carries. One answer covers them all, so each
            // is shown as its own item rather than folded into a summary.
            <ol className="mt-2 space-y-2">
              {[first, ...also].map((r, i) => (
                <li
                  key={i}
                  className="rounded border border-surface-200 px-2 py-1.5 dark:border-surface-700"
                >
                  <p className="text-xs text-surface-700 dark:text-surface-300">
                    <span className="text-surface-500 dark:text-surface-400">{i + 1}.</span>{' '}
                    {r.method && r.path ? (
                      <>
                        <code className="font-mono">
                          {r.method} {r.path}
                        </code>
                        {r.host && <> on {r.host}</>}
                      </>
                    ) : (
                      'The first request'
                    )}
                    {r.money && <span className="font-semibold"> · {show(r.money)}</span>}
                  </p>
                  <BoundFields binds={r.binds} money={r.money} />
                </li>
              ))}
            </ol>
          )}

          <div className="mt-2 flex flex-wrap gap-2">
            <button
              type="button"
              disabled={busy || waiting}
              onClick={() => answer(true)}
              className="rounded-md bg-brand-600 px-2.5 py-1 text-xs font-medium text-white hover:bg-brand-700 disabled:opacity-50"
            >
              {busy
                ? 'Sending…'
                : followup
                  ? 'Send again'
                  : also.length > 0
                    ? also.length === 1
                      ? 'Approve both'
                      : `Approve all ${also.length + 1}`
                    : 'Approve'}
            </button>
            <button
              type="button"
              disabled={busy || waiting}
              onClick={() => answer(false)}
              className="rounded-md border border-surface-300 px-2.5 py-1 text-xs font-medium text-surface-700 hover:bg-surface-50 disabled:opacity-50 dark:border-surface-700 dark:text-surface-300 dark:hover:bg-surface-800"
            >
              {followup
                ? 'Mark as done'
                : also.length === 1
                  ? 'Decline both'
                  : also.length > 0
                    ? 'Decline all'
                    : 'Decline'}
            </button>
          </div>

          {waiting && (
            <p role="status" className="mt-2 text-xs text-surface-600 dark:text-surface-400">
              Waiting for the agent to finish this step. More requests may be added before this
              can be answered.
            </p>
          )}

          {offer && !followup && (
            <p className="mt-2 text-xs text-surface-600 dark:text-surface-400">
              {offer.money ? (
                <>
                  {offer.said}{' '}
                  <a href={offer.href} className="text-brand-700 hover:underline dark:text-brand-300">
                    {offer.action}
                  </a>
                </>
              ) : (
                <>
                  <a href={offer.href} className="text-brand-700 hover:underline dark:text-brand-300">
                    {offer.action}
                  </a>{' '}
                  · {offer.said}
                </>
              )}
            </p>
          )}

          {failed && (
            // Announced, because the person who pressed Approve is the one who
            // needs to know it did not go: the surrounding banner is a `status`
            // deliberately -- the state of the conversation -- and a failure to
            // answer is not that.
            <p role="alert" className="mt-2 text-xs text-red-700 dark:text-red-400">
              {failed}
            </p>
          )}
        </div>
      </div>
    </div>
  )
}
