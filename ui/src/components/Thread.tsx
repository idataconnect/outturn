import {
  ActionBarPrimitive,
  ComposerPrimitive,
  MessagePrimitive,
  SelectionToolbarPrimitive,
  ThreadPrimitive,
  useAui,
  useAuiEvent,
  useAuiState,
} from '@assistant-ui/react'
import { dictationFailure, useDictation } from '../lib/dictation'
import { ReplyFeedback, ReplyThumbs } from './Feedback'
import { ReplyModelChange } from './ModelChange'
import TriggerIcon from './TriggerIcon'
import type { ConnectionUsed, InvokedSkill, SharedNotice, StartedBy } from '../lib/chat'
import { Link } from 'react-router'
import {
  BookText,
  Check,
  CircleSlash,
  Copy,
  FileText,
  Hourglass,
  KeyRound,
  Loader,
  Merge,
  Mic,
  Quote,
  RotateCw,
  Send,
  ShieldAlert,
  Square,
  Users,
  X,
} from 'lucide-react'

import { createContext, useContext, useEffect, useMemo, useRef, useState } from 'react'
import type React from 'react'

import { useMessageAge } from '../lib/useMessageAge'
import type { MessageStatus, Refusal } from '../lib/useChatRuntime'
import MarkdownText, { UserMarkdownText } from './MarkdownText'
import MessageAge from './MessageAge'
import Reasoning from './Reasoning'
import ToolCall from './ToolCall'
import toolRenderers from './toolRenderers'
import Working from './Working'
import SkillMenu from './SkillMenu'
import { compactSession } from '../lib/chat'
import type { SkillCommand } from '../lib/useSkillCommands'
import {
  deleteFile,
  fileUrl,
  uploadFile,
  uploadPastedImage,
  type ResendRecord,
  type StoredFile,
  type WakeRecord,
} from '../lib/chat'
import { ApiError } from '../lib/api'

/** One empty list, so a reply with no connections selects the same value each
 *  render and does not re-render for a fresh `[]`. */
const NO_CONNECTIONS: ConnectionUsed[] = []

/**
 * Thread built from assistant-ui primitives directly, using this project's
 * Tailwind classes. The prebuilt component is distributed through shadcn's
 * generator, which would pull in path aliases, components.json and a second
 * styling convention for no benefit here.
 */

/**
 * Whether a status is one the mark can draw as movement.
 *
 * `waiting` is something has your message and nothing has come back.
 * `retrying` joins it because it is also a turn in flight with nothing on
 * screen yet; it says so in words rather than by moving differently, since a
 * reader cannot be expected to tell two pulse rates apart and guess which
 * means what.
 *
 * `queued` and `steering` are not among them. A message queued behind a reply
 * sits under that reply, which is still wearing the mark -- drawing a second
 * one under the prompt put two marks on screen, and taking the reply's away
 * stopped it animating while it streamed. They keep the hourglass instead: a
 * badge says "in line" without claiming to be where the conversation is.
 *
 * The rest are terminal, and a mark that draws movement has nothing true to
 * say about them. They stay as badges under the prompt.
 */
/** What a settled approval left in the transcript. See `chat.ts`. */
type ApprovalRecord = {
  requires: string
  approved: boolean
  /** How many requests it answered: more than one for an approval set. */
  requests?: number
  answered_by_name?: string | null
  note?: string | null
}

function heldLabel(status: MessageStatus): string | null {
  switch (status.kind) {
    case 'waiting':
      return 'Waiting for the model'
    case 'retrying':
      return 'Starting over: the runtime was lost'
    case 'held':
      return 'Paused: waiting on a person'
    default:
      return null
  }
}

/**
 * Where a message ended up, shown under the message it is about.
 *
 * Only the states a turn can finish in. While a turn is in flight the mark on
 * the reply says so instead -- one shape for the whole life of a turn, rather
 * than a spinner here handing over to a different animation there.
 *
 * A failure gets a button, not a badge. The old red cross said what happened
 * and left the reader with nothing to do about it: the turn would not retry
 * on its own, and a refresh retried it once by accident rather than because
 * anybody asked. Choosing when to try again is the reader's to make.
 */
/**
 * A turn the model's provider declined. A card rather than the red failure
 * line: nothing broke, trying again would be declined the same way, and what
 * usually helps -- a conversation without this one in it -- is one click away.
 * The provider's own words and category are there for whoever wants them.
 */
/** Where a new conversation with this agent starts, for a refusal card
 *  wherever in the thread it is drawn. */
const NewSessionHref = createContext<string | undefined>(undefined)

function RefusalCard({
  refusal,
  newSessionHref,
}: {
  refusal: Refusal
  newSessionHref?: string
}) {
  return (
    <div
      role="status"
      className="mt-2 w-full max-w-md rounded-lg border border-amber-300 dark:border-amber-700/60 bg-amber-50 dark:bg-amber-950/30 px-4 py-3 text-sm text-surface-800 dark:text-surface-100"
    >
      <p className="flex items-start gap-2">
        <ShieldAlert size={16} className="mt-0.5 shrink-0 text-amber-600 dark:text-amber-400" aria-hidden />
        <span>
          This conversation tripped the model's safety checks. It may be a false positive;
          starting a new session usually clears it.
        </span>
      </p>
      <div className="mt-3 flex items-center justify-between gap-3">
        <details className="text-xs text-surface-600 dark:text-surface-400">
          <summary className="cursor-pointer select-none">Details</summary>
          <dl className="mt-2 grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
            {refusal.category && (
              <>
                <dt className="text-surface-500">Category</dt>
                <dd className="font-mono">{refusal.category}</dd>
              </>
            )}
            {refusal.model && (
              <>
                <dt className="text-surface-500">Model</dt>
                <dd className="font-mono">{refusal.model}</dd>
              </>
            )}
            <dt className="text-surface-500">Reason</dt>
            <dd>{refusal.reason}</dd>
          </dl>
        </details>
        {newSessionHref && (
          <Link
            to={newSessionHref}
            className="shrink-0 self-start rounded-md bg-amber-600 hover:bg-amber-700 dark:bg-amber-500 dark:hover:bg-amber-400 px-3 py-1.5 text-xs font-medium text-white dark:text-surface-950"
          >
            New session
          </Link>
        )}
      </div>
    </div>
  )
}

function StatusLine({
  status,
  onRetry,
  newSessionHref,
}: {
  status: MessageStatus
  onRetry?: () => void
  newSessionHref?: string
}) {
  if (status.kind === 'refused') {
    return <RefusalCard refusal={status.refusal} newSessionHref={newSessionHref} />
  }

  if (status.kind === 'failed') {
    return (
      // Wrapped in an alert rather than left as a button somebody has to
      // notice: a turn that failed is news, and a reader using a screen
      // reader was told nothing at all -- the button announced itself only
      // once they had already found it.
      <span role="alert" className="contents">
        <button
          type="button"
          onClick={onRetry}
          disabled={!onRetry}
          className="mt-1 inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-xs text-red-700 dark:text-red-400 hover:bg-red-50 dark:hover:bg-red-950/40 disabled:hover:bg-transparent disabled:cursor-default"
          title={`Failed: ${status.message}`}
          aria-label={`Failed: ${status.message}. Run the turn again.`}
        >
          <RotateCw size={12} aria-hidden />
          Try again
        </button>
      </span>
    )
  }

  const { icon, label, tone } = describe(status)
  return (
    <span
      className={`mt-1 inline-flex items-center ${tone}`}
      title={label}
      role="status"
      aria-label={label}
    >
      {icon}
    </span>
  )
}

function describe(status: MessageStatus): {
  icon: React.ReactNode
  label: string
  tone: string
} {
  const muted = 'text-surface-500 dark:text-surface-400'
  switch (status.kind) {
    case 'queued':
      return {
        icon: <Hourglass size={14} aria-hidden />,
        label: 'Queued',
        tone: muted,
      }
    case 'steering':
      return {
        icon: <Hourglass size={14} aria-hidden />,
        label: 'Queued: it will join the reply being written',
        tone: muted,
      }
    case 'absorbed':
      return {
        icon: <Merge size={14} aria-hidden />,
        label: 'Folded into the reply in progress',
        tone: muted,
      }
    case 'silent':
      // Not red: nothing failed, and dressing it as an error sends somebody
      // looking for a fault that was never recorded. What the reader needs is
      // to know the turn is over so they can say something else.
      return {
        icon: <CircleSlash size={14} aria-hidden />,
        label: 'The agent ended its turn without replying',
        tone: 'text-amber-700 dark:text-amber-400',
      }
    default:
      // Every in-flight state is drawn by the mark, not here. Unreachable
      // while `heldLabel` and this agree on which is which, and typed as
      // never so that adding a state to `MessageStatus` without deciding
      // where it belongs fails the build rather than drawing nothing.
      return { icon: null, label: '', tone: muted }
  }
}

/** "Sam", "Sam and Lee", "Sam, Lee and Kim". */
function listed(names: string[]): string {
  if (names.length <= 1) return names[0] ?? ''
  return `${names.slice(0, -1).join(', ')} and ${names[names.length - 1]}`
}

/**
 * Said under a prompt before its turn runs: the turn may reach these hosts as
 * the person who sent it, and what comes back will be in a conversation the
 * others here read too. Across the width, for everybody, because it is about
 * the conversation rather than something the sender typed.
 */
function SharedMark({ shared }: { shared: SharedNotice }) {
  return (
    <p
      className="mt-1 flex w-full items-start gap-1.5 text-xs text-surface-600 dark:text-surface-400"
      role="note"
    >
      <Users size={12} className="mt-0.5 shrink-0" aria-hidden />
      <span>
        Requests to{' '}
        {shared.hosts.map((host, i) => (
          <span key={host}>
            {i > 0 && (i === shared.hosts.length - 1 ? ' and ' : ', ')}
            <span className="font-mono">{host}</span>
          </span>
        ))}{' '}
        go as {shared.name} from here on. What they bring back is in this conversation, which{' '}
        {listed(shared.with)} can read too.
      </span>
    </p>
  )
}

function UserMessage({
  onRetry,
  newSessionHref,
}: {
  onRetry?: (messageId: string) => void
  newSessionHref?: string
}) {
  const status = useAuiState(
    (s) => (s.message.metadata.custom?.status as MessageStatus | null | undefined) ?? null,
  )
  const id = useAuiState((s) => s.message.id)
  const wake = useAuiState((s) => s.message.metadata.custom?.wake as WakeRecord | null | undefined)
  const resend = useAuiState(
    (s) => s.message.metadata.custom?.resend as ResendRecord | null | undefined,
  )

  const finishedAt = useAuiState(
    (s) => s.message.metadata.custom?.finishedAt as string | null | undefined,
  )
  const { phrase, shown, handlers } = useMessageAge(id ?? '', finishedAt)
  const trigger = useAuiState(
    (s) => s.message.metadata.custom?.trigger as Pick<StartedBy, 'kind' | 'name'> | null | undefined,
  )
  const skill = useAuiState(
    (s) => s.message.metadata.custom?.skill as InvokedSkill | null | undefined,
  )
  const shared = useAuiState(
    (s) => s.message.metadata.custom?.shared as SharedNotice | null | undefined,
  )
  const typed = useAuiState((s) =>
    s.message.content.some((p) => p.type === 'text' && p.text.trim() !== ''),
  )
  const held = status ? heldLabel(status) : null
  if (wake) return <WakeMark wake={wake} />
  if (resend) return <ResendMark resend={resend} />
  return (
    <MessagePrimitive.Root className="flex flex-col items-end">
      {trigger ? (
        // Across the width, like the other things nobody typed: on the
        // reader's side in their color it read as though they had sent it.
        <div
          {...handlers}
          tabIndex={-1}
          className="w-full min-w-0 [overflow-wrap:anywhere] rounded-lg border border-surface-200 dark:border-surface-700 bg-surface-50 dark:bg-surface-800/60 px-4 py-2 text-sm text-surface-800 dark:text-surface-200"
        >
          <p className="mb-1 flex items-center gap-1.5 text-[10px] font-medium tracking-wide uppercase text-surface-500 dark:text-surface-400">
            <TriggerIcon kind={trigger.kind} className="w-3 h-3" />
            {trigger.name ? `${trigger.name} · ${trigger.kind}` : trigger.kind}
          </p>
          <MessagePrimitive.Parts components={{ Text: UserMarkdownText }} />
        </div>
      ) : (
        <div
          {...handlers}
          tabIndex={-1}
          className="group user max-w-[75%] min-w-0 [overflow-wrap:anywhere] px-4 py-2 rounded-lg text-sm bg-brand-700 hover:bg-brand-600 dark:bg-brand-600 dark:hover:bg-brand-500 text-white"
        >
          {skill && (
            <p className={typed ? 'mb-1' : undefined}>
              <SkillChip skill={skill} tone="sent" />
            </p>
          )}
          {/* A pick with nothing typed is the chip alone, not a chip over an
              empty paragraph. */}
          {(typed || !skill) && <MessagePrimitive.Parts components={{ Text: UserMarkdownText }} />}
        </div>
      )}
      <MessageAge phrase={phrase} shown={shown} align="right" />
      {shared && <SharedMark shared={shared} />}
      {/* Terminal states stay with the message they are about, on the right
          where it sits. */}
      {!held && status && (
        <StatusLine
          status={status}
          onRetry={onRetry && id ? () => onRetry(id) : undefined}
          newSessionHref={newSessionHref}
        />
      )}
      {/* In flight, the mark goes to the left instead: it is the same mark the
          reply will wear, and the reply arrives on that side. Kept in one
          place for the whole turn, so it reads as one object changing
          character rather than something that crosses the pane when the first
          token lands. `self-start` because this row is right-aligned for the
          message itself. */}
      {held && (
        <span className="self-start">
          <Working phase="held" label={held} />
        </span>
      )}
    </MessagePrimitive.Root>
  )
}

/**
 * A skill picked from the `/` menu: in the composer while the message is
 * being written, and on the message once it is sent. The same icon the
 * navigation gives skills, so it reads as one of them rather than as text.
 *
 * Named for a screen reader as what it is, since the icon says nothing to
 * somebody listening.
 */
function SkillChip({
  skill,
  tone,
  onRemove,
}: {
  skill: InvokedSkill
  /** On a sent message, which sits on the brand color; or in the composer. */
  tone: 'sent' | 'draft'
  onRemove?: () => void
}) {
  const colors =
    tone === 'sent'
      ? 'bg-white/15 text-white'
      : 'bg-brand-50 text-brand-800 border border-brand-200 dark:bg-brand-950/40 dark:text-brand-200 dark:border-brand-900'
  return (
    <span
      className={`relative inline-flex items-center gap-1 max-w-full rounded-full px-2 py-0.5 text-xs font-medium ${colors}`}
    >
      <BookText size={12} className="shrink-0" aria-hidden />
      <span className="sr-only">Skill: </span>
      <span className="truncate">{skill.name}</span>
      {onRemove && (
        <button
          type="button"
          onClick={onRemove}
          aria-label={`Remove the skill ${skill.name}`}
          title="Remove the skill"
          className="-mr-1 rounded-full p-0.5 hover:bg-brand-100 dark:hover:bg-brand-900"
        >
          <X size={10} aria-hidden />
        </button>
      )}
    </span>
  )
}

/**
 * Where the agent woke, drawn across the width like an approval's record.
 *
 * What the agent was told is not shown: it is written for a model, and the
 * reader already has everything in it -- the reason they saw on the banner, the
 * messages they sent above this. What they have not seen is that the wait is
 * over and why it ended, which is what this says.
 */
function WakeMark({ wake }: { wake: WakeRecord }) {
  const at = (iso: string) =>
    new Date(iso).toLocaleTimeString(undefined, { hour: 'numeric', minute: '2-digit' })
  const answering = wake.answers?.length ?? 0
  return (
    <MessagePrimitive.Root className="flex justify-center">
      <div className="my-2 w-full rounded-lg border border-brand-200 bg-brand-50 px-4 py-2 text-xs text-brand-900 dark:border-brand-900 dark:bg-brand-950/40 dark:text-brand-200">
        <p className="mb-1 text-[10px] font-medium tracking-wide uppercase">
          {wake.kind === 'timer' ? 'Timer' : 'Awake'}
        </p>
        <p>
          {wake.kind === 'timer'
            ? `A timer set at ${at(wake.set_at)} went off`
            : wake.woken_by
              ? `${wake.woken_by} woke the agent at ${at(wake.woke_at)}, before ${at(wake.due_at)}`
              : `Slept from ${at(wake.set_at)} to ${at(wake.woke_at)}`}
          {wake.reason ? `: ${wake.reason}` : '.'}
        </p>
        {answering > 0 && (
          <p className="mt-1 text-brand-700 dark:text-brand-300">
            Answering {answering === 1 ? 'the message' : `the ${answering} messages`} sent
            meanwhile.
          </p>
        )}
      </div>
    </MessagePrimitive.Root>
  )
}

/** The note a resent request's turn begins with, drawn as the boundary it is. */
function ResendMark({ resend }: { resend: ResendRecord }) {
  return (
    <MessagePrimitive.Root className="flex justify-center">
      <div className="my-2 w-full rounded-lg border border-brand-200 bg-brand-50 px-4 py-2 text-xs text-brand-900 dark:border-brand-900 dark:bg-brand-950/40 dark:text-brand-200">
        <p className="mb-1 text-[10px] font-medium tracking-wide uppercase">Sent again</p>
        <p>
          {resend.by} asked for the approved {resend.requires} to be sent again.
        </p>
      </div>
    </MessagePrimitive.Root>
  )
}

/** Nothing: an empty reply says its state under the prompt instead. */
function Nothing() {
  return null
}

function AssistantMessage() {
  // A reply with nothing in it yet is not drawn. The row exists from the
  // moment the turn starts so deltas have somewhere to attach, but an empty
  // bubble tells the reader nothing true -- the status under their own
  // message does. The first delta or tool call makes it appear.
  const empty = useAuiState((s) =>
    s.message.content.every((part) => part.type === 'text' && part.text === ''),
  )
  // A compaction summary, which the agent wrote about the conversation rather
  // than said in it. Drawn across the width as a marked boundary instead of as
  // a reply: everything above it is what the agent still remembers of what
  // came before, and a reader who cannot see that their conversation was
  // compacted cannot tell why it stopped referring to something.
  const summary = useAuiState((s) => s.message.metadata.custom?.summary === true)
  // What somebody decided about an approval. Drawn across the width like a
  // summary and for the same reason: the agent did not say it, and shown as
  // speech it reads as the agent announcing its own authorization.
  const approval = useAuiState(
    (s) => s.message.metadata.custom?.approval as ApprovalRecord | null | undefined,
  )
  // Whether this reply's turn is still going. Said under the reply rather than
  // under the prompt, because by now the reply exists: the gap this covers is
  // the one after some text has arrived, where a tool call is being set up and
  // nothing streams. `StatusLine`'s `waiting` has ended by then, and without
  // this a half-finished reply is indistinguishable from a finished one.
  // Read from the job rather than from `message.status`: assistant-ui marks
  // only the thread's last message running, and a message queued behind this
  // reply is last.
  const running = useAuiState((s) => s.message.metadata.custom?.live === true)
  // The newest reply in the transcript, which is the only one that wears the
  // finished mark. Taken from the transcript rather than from what this tab
  // watched: a component only knows what it saw, so every reply it watched
  // finish would keep its line and a refresh would clear them all.
  const newest = useAuiState((s) => s.message.metadata.custom?.newest === true)
  // A reply whose turn was cut off and started again. Said under it, because
  // what follows is the retry's answer and not a second thought.
  const interrupted = useAuiState((s) => s.message.metadata.custom?.interrupted === true)
  // Cut off by the provider declining, rather than by anything failing: the
  // card says so where the note would have said "interrupted".
  const refusal = useAuiState(
    (s) => s.message.metadata.custom?.refusal as Refusal | null | undefined,
  )
  const newSessionHref = useContext(NewSessionHref)
  const restarted = useAuiState((s) => s.message.metadata.custom?.restarted === true)
  // Whose own keys this reply's requests went out with, by host: recorded by
  // the platform, not written by the agent.
  const connections = useAuiState(
    (s) => (s.message.metadata.custom?.connections as ConnectionUsed[] | undefined) ?? NO_CONNECTIONS,
  )

  const id = useAuiState((s) => s.message.id)
  // Hooks run before the early returns below, so the age is wired up whether or
  // not this particular message ends up drawn.
  const finishedAt = useAuiState(
    (s) => s.message.metadata.custom?.finishedAt as string | null | undefined,
  )
  const { phrase, shown, handlers } = useMessageAge(id ?? '', finishedAt)
  if (empty) return null

  if (approval) {
    const who = approval.answered_by_name ?? 'Somebody'
    return (
      <MessagePrimitive.Root className="flex justify-center">
        <div
          className={`my-2 w-full rounded-lg border px-4 py-2 text-xs ${
            approval.approved
              ? 'border-green-300 bg-green-50 text-green-900 dark:border-green-900 dark:bg-green-950/40 dark:text-green-200'
              : // A decision, not a failure: drawn plainly rather than in red.
                'border-surface-300 bg-surface-50 text-surface-800 dark:border-surface-700 dark:bg-surface-800 dark:text-surface-200'
          }`}
        >
          <p className="mb-1 text-[10px] font-medium tracking-wide uppercase">
            {approval.approved ? 'Approved' : 'Declined'}
          </p>
          <p>
            {who} {approval.approved ? 'approved' : 'declined'}{' '}
            {(approval.requests ?? 1) > 1 ? (
              <>
                {approval.requests === 2 ? 'both' : `all ${approval.requests}`}{' '}
                <span className="font-mono">{approval.requires}</span> requests.
              </>
            ) : (
              <>
                this <span className="font-mono">{approval.requires}</span>.
              </>
            )}
          </p>
          {approval.note && approval.note.trim() !== '' && (
            <p className="mt-1 italic">{approval.note}</p>
          )}
        </div>
      </MessagePrimitive.Root>
    )
  }

  if (summary) {
    return (
      <MessagePrimitive.Root className="flex justify-center">
        <div className="w-full my-2 px-4 py-2 rounded-lg text-xs bg-surface-50 dark:bg-surface-900/60 border border-dashed border-surface-300 dark:border-surface-700 text-surface-600 dark:text-surface-400">
          <p className="font-medium mb-1 uppercase tracking-wide text-[10px]">
            Earlier messages, summarized
          </p>
          <MessagePrimitive.Parts components={{ Text: MarkdownText, Empty: Nothing }} />
        </div>
      </MessagePrimitive.Root>
    )
  }

  return (
    // Handlers on the whole reply rather than on the bubble alone. The footer
    // is a sibling of the bubble, so reaching down to click Copy left the
    // bubble, called `hide`, and faded the button out from under the pointer
    // on its way to it.
    <MessagePrimitive.Root {...handlers} className="flex flex-col items-start">
      <div
        tabIndex={-1}
        className="max-w-[75%] min-w-0 [overflow-wrap:anywhere] px-4 py-2 rounded-lg text-sm bg-white dark:bg-surface-900 border border-surface-200 dark:border-surface-800 text-surface-900 dark:text-surface-100"
      >
        {/* Tools show the verb the model wrote. A tool that shows more has a
            renderer in `toolRenderers` written for it specifically -- the
            fallback deliberately cannot, because whatever it did show would
            arrive by default on every tool added afterwards. */}
        <MessagePrimitive.Parts
          components={{
            Text: MarkdownText,
            Empty: Nothing,
            Reasoning,
            tools: { by_name: toolRenderers, Fallback: ToolCall },
          }}
        />
      </div>
      {refusal && (
        <div className="flex w-full justify-start">
          <RefusalCard refusal={refusal} newSessionHref={newSessionHref} />
        </div>
      )}
      {connections.length > 0 && (
        <p className="mt-1 flex flex-wrap items-center gap-x-1 text-xs text-surface-500 dark:text-surface-400">
          <KeyRound size={12} aria-hidden />
          {connections.map((c, i) => (
            <span key={`${c.user_id}:${c.host}`}>
              {i > 0 && '; '}
              Used {c.name ?? 'somebody'}&apos;s connection to{' '}
              <span className="font-mono">{c.host}</span>
            </span>
          ))}
        </p>
      )}
      {interrupted && !refusal && (
        <p className="mt-1 text-xs italic text-surface-500 dark:text-surface-400">
          {/* Only promising a reply below when there is one: a retry can run
              to the end and say nothing, and then there is nothing to find. */}
          {restarted ? 'Interrupted here. The agent started this reply again below.' : 'Interrupted here.'}
        </p>
      )}
      <div className="flex items-center gap-1">
        <MessageAge phrase={phrase} shown={shown} />
        {/* Copy, which until now meant selecting the reply by hand and
            dragging to its end -- awkward on a long answer and impossible to
            do exactly, because the selection takes the age and the mark with
            it. Shown on hover rather than always: it is worth having and not
            worth a permanent button under every reply.

            Tied to `shown`, which is what the age uses, rather than to a
            hover of its own. Two conditions meant two answers: the age is on
            the bubble and times out after twenty seconds, while a CSS hover
            on the whole row has no timer and covers the footer as well -- so
            a long hover, or a pointer over the footer, left the icon sitting
            there beside nothing.

            `hideWhenRunning` because a half-written reply is not the thing
            anybody means to copy. */}
        <ActionBarPrimitive.Root
          hideWhenRunning
          className={`transition-opacity ${shown ? 'opacity-100' : 'opacity-0'} focus-within:opacity-100`}
        >
          <ActionBarPrimitive.Copy
            // Long enough to be seen without the tick becoming the resting
            // state of a button somebody copies from twice.
            copiedDuration={1500}
            aria-label="Copy this reply"
            title="Copy this reply"
            className="p-1 rounded text-surface-400 hover:text-surface-700 dark:hover:text-surface-200 hover:bg-surface-100 dark:hover:bg-surface-800 [&[data-copied]]:text-brand-600 dark:[&[data-copied]]:text-brand-400"
          >
            {/* Two icons, one shown at a time by the data attribute the
                primitive sets: no state of our own to keep in step with it. */}
            <Copy size={13} aria-hidden className="[[data-copied]_&]:hidden" />
            <Check size={13} aria-hidden className="hidden [[data-copied]_&]:block" />
          </ActionBarPrimitive.Copy>
        </ActionBarPrimitive.Root>
        {/* Our own thumbs rather than assistant-ui's: theirs submit on the
            click, and a verdict here asks first what it is about. */}
        <ReplyThumbs shown={shown} />
      </div>
      <ReplyModelChange />
      <ReplyFeedback />
      {/* Kept mounted after the turn ends so the mark can finish: it draws its
          dots together into a line rather than vanishing, which is what
          distinguishes a reply that is done from one still being written.
          Dropped outright when a newer reply takes the mark -- there is
          always one further down the thread now, so a copy fading out up here
          is a second mark rather than a softer ending.

          `newest` alone, not `running || newest`. A turn that crashed
          mid-generation leaves a reply the agent resumes when the next
          message arrives -- so an older reply can be running while a newer
          one exists, and the pair drew two marks at once: a settled line on
          the new one and a traveling swell on the old. The mark says where
          the conversation is, and the conversation is at its last reply
          whichever one the agent happens to be finishing. */}
      {newest && <Working phase={running ? 'running' : 'done'} />}
    </MessagePrimitive.Root>
  )
}

/** An image pasted into this message, stored but not yet sent. */
type Attachment = {
  /** Where it was stored, which is what the model is told to look at. */
  path: string
  /** A local object URL for an image, so the preview costs no round trip.
   *  Absent for anything that is not an image: a thumbnail of a PDF or a CSV
   *  would be a gray rectangle pretending to be a preview, and the name is
   *  the thing somebody actually recognizes it by. */
  preview?: string
  /** What to call it in the chip. The stored name rather than the path,
   *  which is longer and mostly the part every file shares. */
  name: string
}

export default function Thread({
  disabled,
  readOnly,
  stopping,
  focusRequest = 0,
  sessionId,
  onStoredChange,
  takeAttachmentsRef,
  skills = [],
  onRetry,
  newSessionHref,
  onLoadEarlier,
  loadingEarlier,
}: {
  disabled?: boolean
  /** There is a session, but this reader may not say anything in it. Told
   *  apart from `disabled` so the box does not offer "start a session first",
   *  which is advice somebody who already has one cannot act on. It says
   *  nothing at all instead: a disabled box needs no caption. */
  readOnly?: boolean
  /** A stop has been asked for and the turn has not ended yet. */
  stopping?: boolean
  /** Changed to put the cursor in the composer, e.g. for a session just chosen. */
  focusRequest?: number
  /** Where a pasted image is stored. Absent before a session exists, which is
   *  also when there is nowhere to put one. */
  sessionId?: string | null
  /** Told when a pasted image is stored or removed, so the files panel can
   *  show what the composer just did to it. */
  onStoredChange?: (error?: string) => void
  /** Filled with a function the runtime calls at send, to collect what this
   *  composer has attached. Held by the page because the runtime is created
   *  there, while the attachments live here with the composer that made them. */
  takeAttachmentsRef?: React.MutableRefObject<(() => string) | null>
  /** Loads the page before the oldest message shown; absent when there is none. */
  onLoadEarlier?: () => void
  loadingEarlier?: boolean
  /** What the `/` menu offers: the skills this session's agent is bound to.
   *  Passed in rather than fetched here, because which agent it is belongs to
   *  the page that knows which session is open. */
  skills?: SkillCommand[]
  /** Runs a failed turn again. Owned by the runtime rather than here, because
   *  the failure it has to clear is runtime state -- and clearing it locally
   *  is what makes the mark change under the hand that pressed the button,
   *  rather than a poll cycle later. */
  onRetry?: (messageId: string) => void
  /** Where a new conversation with this agent starts, offered when one is
   *  what would help -- after a refusal. */
  newSessionHref?: string
}) {
  // `autoFocus` only speaks for the first mount, and the thread outlives
  // every change of session -- so a session chosen from the sidebar left
  // the cursor on the link that chose it, and the first thing anyone did
  // was click into the box. Held until the composer is enabled, because the
  // first session of all enables it a render after the request is made.
  const input = useRef<HTMLTextAreaElement>(null)
  const focused = useRef(0)
  const [pasting, setPasting] = useState(false)
  const dictation = useDictation()
  /** A drag is over the box. Only for the outline: the drop is what stores
   *  anything, and a drag that leaves again must put the box back. */
  const [dragging, setDragging] = useState(false)
  /** Images pasted into this message and not yet sent, with a local preview. */
  const [attached, setAttached] = useState<Attachment[]>([])

  // Which of the two buttons the composer offers. assistant-ui's own
  // `isEmpty` counts its attachments, which are always none here: a pasted
  // image is stored as a session file and referenced by path, so the only
  // record that one is waiting is `attached`. Counting it is what keeps the
  // send button offered to somebody who pasted a screenshot and typed
  // nothing.
  const aui = useAui()
  // A skill picked from the `/` menu, held in the composer's run config until
  // send: that is where assistant-ui carries what a message is sent with
  // besides its words, so every way of sending takes it along and the runtime
  // reads it from the message it is handed.
  const invoked = useAuiState(
    (s) => (s.composer.runConfig?.custom as { skill?: InvokedSkill } | undefined)?.skill ?? null,
  )
  const textEmpty = useAuiState((s) => s.composer.isEmpty)
  const invoke = (command: SkillCommand) =>
    aui.composer().setRunConfig({ custom: { skill: { slug: command.id, name: command.label } } })
  const dropSkill = () => aui.composer().setRunConfig({})
  // Sent with the message it was picked for, and not with the next one.
  useAuiEvent('composer.send', dropSkill)
  /**
   * A pick with nothing typed is a message too, but the composer will not
   * send one with no text -- so that case is appended here, the way the
   * composer would have, and the form's own submit is skipped.
   */
  const sendSkillAlone = (e: React.FormEvent) => {
    if (!invoked || !textEmpty) return
    e.preventDefault()
    void aui.thread().append({ role: 'user', content: [], runConfig: { custom: { skill: invoked } } })
    dropSkill()
  }
  const composerEmpty = textEmpty && attached.length === 0 && !invoked
  // Stop is what an empty composer offers mid-run, and the only state in
  // which the send button is not the more useful of the two. `canCancel`
  // rather than the thread's `isRunning`, so the stop is never shown by a
  // runtime that could not honor it.
  const canCancel = useAuiState((s) => s.composer.canCancel)
  const showSend = !canCancel || !composerEmpty

  // The previews are object URLs, which the browser holds until they are
  // revoked. Left alone they accumulate for as long as the tab is open.
  useEffect(() => {
    return () => {
      for (const image of attached) {
        if (image.preview) URL.revokeObjectURL(image.preview)
      }
    }
    // Only on unmount: revoking on every change would kill previews still
    // being shown, and each chip revokes its own when it is removed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  // Sending is what turns an attachment into part of the message: the model
  // is told the path, which is what `describe_image` takes, so it can look
  // without anyone having to type the name out. Handed to the runtime rather
  // than called here, because the composer's submit goes through it.
  useEffect(() => {
    if (!takeAttachmentsRef) return
    takeAttachmentsRef.current = () => {
      // Named by what it is, because the two are read differently at the
      // other end: `describe_image` takes an image, and anything else is a
      // file the agent opens with whatever its skills give it. A PDF
      // announced as an image would send it to the wrong tool.
      const references = attached
        .map((item) =>
          item.preview ? `[image: ${item.path}]` : `[file: ${item.path}]`,
        )
        .join('\n')
      // Forgotten as they are taken: they belong to the message just sent,
      // and the previews are no longer anybody's to show.
      for (const image of attached) {
        if (image.preview) URL.revokeObjectURL(image.preview)
      }
      setAttached([])
      return references
    }
    return () => {
      if (takeAttachmentsRef) takeAttachmentsRef.current = null
    }
  }, [attached, takeAttachmentsRef])

  async function removeAttachment(image: Attachment) {
    setAttached((current) => current.filter((a) => a.path !== image.path))
    if (image.preview) URL.revokeObjectURL(image.preview)
    // Removed means removed. The file is already stored, and leaving it would
    // mean a screenshot somebody pasted by mistake is still there for the
    // agent to read -- the surprise in the direction that matters.
    if (sessionId) {
      try {
        await deleteFile(sessionId, image.path)
        onStoredChange?.()
      } catch (e) {
        onStoredChange?.(e instanceof ApiError ? e.message : 'could not remove that image')
      }
    }
  }

  // An image on the clipboard is a Blob with no name, so it cannot go through
  // the file path that drag-and-drop uses. It is stored the moment it is
  // pasted rather than held in the composer: the agent reads it by path, so
  // something that exists is something it can be asked about, and a paste
  // that vanished when the tab closed would be worse than one that landed
  // somewhere visible in the files panel.
  async function onPaste(event: React.ClipboardEvent<HTMLTextAreaElement>) {
    const images = Array.from(event.clipboardData?.items ?? []).filter(
      (item) => item.kind === 'file' && item.type.startsWith('image/'),
    )
    if (images.length === 0) return
    // Only once there is an image: a paste of ordinary text must land in the
    // box as text, and calling preventDefault on everything would eat it.
    event.preventDefault()
    if (!sessionId) return

    setPasting(true)
    try {
      for (const item of images) {
        const blob = item.getAsFile()
        if (!blob) continue
        try {
          const stored = await uploadPastedImage(sessionId, blob)
          setAttached((current) => [
            ...current,
            {
              path: stored.path,
              preview: URL.createObjectURL(blob),
              name: stored.path.split('/').pop() ?? stored.path,
            },
          ])
          onStoredChange?.()
        } catch (e) {
          onStoredChange?.(e instanceof ApiError ? e.message : 'could not store that image')
        }
      }
    } finally {
      setPasting(false)
    }
  }
  // A file dropped on the box, stored the same way a pasted image is and
  // referenced the same way afterwards. The difference is only that this one
  // arrived with a name of its own, so nothing has to be invented for it.
  //
  // Everything is accepted rather than images alone. The agent reads a stored
  // file by path, and what it can do with a CSV or a PDF is a question for the
  // agent and its skills -- refusing here would decide it on their behalf, and
  // wrongly for any workspace that installed something to handle it.
  // A HEIC photo is stored as a JPEG, and most browsers cannot show the
  // HEIC that was dropped, so its thumbnail is the JPEG the server made.
  async function thumbnail(
    sessionId: string,
    stored: StoredFile,
    file: File,
  ): Promise<string | undefined> {
    if (!stored.converted_from) {
      return file.type.startsWith('image/') ? URL.createObjectURL(file) : undefined
    }
    // The whole file rather than the preview, which stops at 256KB and would
    // show a converted phone photo cut off partway down.
    const scoped = stored.path.split('/').map(encodeURIComponent).join('/')
    const response = await fetch(fileUrl(sessionId, scoped), {
      credentials: 'include',
    }).catch(() => undefined)
    if (!response?.ok) return undefined
    return URL.createObjectURL(await response.blob())
  }

  async function storeDropped(files: File[]) {
    if (!sessionId || files.length === 0) return
    setPasting(true)
    try {
      for (const file of files) {
        try {
          const stored = await uploadFile(sessionId, 'session', file)
          const preview = await thumbnail(sessionId, stored, file)
          setAttached((current) => [
            ...current,
            {
              path: stored.path,
              // A preview for an image, nothing for anything else: a
              // thumbnail of a spreadsheet is a gray rectangle that has to be
              // read to be understood, which is what the name is for.
              preview,
              name: file.name,
            },
          ])
          onStoredChange?.()
        } catch (e) {
          onStoredChange?.(
            e instanceof ApiError ? e.message : `could not store ${file.name}`,
          )
        }
      }
    } finally {
      setPasting(false)
    }
  }

  function onDragOver(event: React.DragEvent) {
    // Only for a drag carrying files. Dragging selected text within the box
    // is an ordinary edit, and claiming it here would break moving a word.
    if (!Array.from(event.dataTransfer.types).includes('Files')) return
    // Both, every time: without preventDefault the browser navigates to the
    // file instead, and it has to be called on the drag as well as the drop.
    event.preventDefault()
    event.dataTransfer.dropEffect = disabled || !sessionId ? 'none' : 'copy'
    if (!disabled && sessionId) setDragging(true)
  }

  function onDragLeave(event: React.DragEvent) {
    // A drag crossing into a child fires leave on the parent, so the outline
    // would flicker over any element inside the box. `relatedTarget` is where
    // the pointer went; still inside means it never left.
    if (event.currentTarget.contains(event.relatedTarget as Node | null)) return
    setDragging(false)
  }

  function onDrop(event: React.DragEvent) {
    if (!Array.from(event.dataTransfer.types).includes('Files')) return
    event.preventDefault()
    setDragging(false)
    if (disabled || !sessionId) return
    void storeDropped(Array.from(event.dataTransfer.files))
  }

  useEffect(() => {
    if (disabled || focusRequest === focused.current) return
    focused.current = focusRequest
    input.current?.focus()
  }, [focusRequest, disabled])

  // Bound once rather than inline, so every user message is not rerendered by
  // a new component identity each time this one renders.
  const UserMessageWithRetry = useMemo(
    () => function Bound() {
      return <UserMessage onRetry={onRetry} newSessionHref={newSessionHref} />
    },
    [onRetry, newSessionHref],
  )

  return (
    <NewSessionHref.Provider value={newSessionHref}>
      <ThreadPrimitive.Root className="flex flex-col h-full">
        <ThreadPrimitive.Viewport className="flex-1 overflow-auto p-6 space-y-4">
          <ThreadPrimitive.Empty>
            <p className="text-sm text-surface-600 dark:text-surface-400">
              {disabled ? 'Start a session to begin chatting.' : 'Send a message to begin.'}
            </p>
          </ThreadPrimitive.Empty>

          {onLoadEarlier && (
            <div className="flex justify-center">
              <button
                type="button"
                onClick={onLoadEarlier}
                disabled={loadingEarlier}
                className="text-sm text-surface-600 dark:text-surface-400 hover:text-surface-900 dark:hover:text-surface-100 underline underline-offset-2 disabled:opacity-50"
              >
                {loadingEarlier ? 'Loading…' : 'Earlier messages'}
              </button>
            </div>
          )}

          <ThreadPrimitive.Messages
            components={{
              UserMessage: UserMessageWithRetry,
              AssistantMessage,
            }}
          />
        </ThreadPrimitive.Viewport>

        {/* Floats at whatever was selected, in whichever reply. The primitive
            does the detection, keeps the selection from being cleared by its
            own mousedown, and refuses a selection spanning two messages --
            which would quote a question and an answer as though the agent had
            said both. */}
        <SelectionToolbarPrimitive.Root className="z-50 flex items-center rounded-md border border-surface-200 dark:border-surface-700 bg-white dark:bg-surface-800 shadow-lg p-0.5">
          <SelectionToolbarPrimitive.Quote className="inline-flex items-center gap-1 px-2 py-1 rounded text-xs text-surface-700 dark:text-surface-200 hover:bg-surface-100 dark:hover:bg-surface-700">
            <Quote size={12} aria-hidden />
            Quote
          </SelectionToolbarPrimitive.Quote>
        </SelectionToolbarPrimitive.Root>

        {/* The passage waiting to go with the next message. Shown because a
            quote taken and then forgotten is a quote somebody sends by
            accident, and the composer otherwise looks exactly as it did. */}
        <ComposerPrimitive.Quote>
          <div className="flex items-start gap-2 px-4 pt-3 text-xs text-surface-600 dark:text-surface-400">
            <span className="mt-0.5 w-0.5 self-stretch rounded bg-surface-300 dark:bg-surface-600 shrink-0" />
            <ComposerPrimitive.QuoteText className="flex-1 line-clamp-3 italic" />
            <ComposerPrimitive.QuoteDismiss
              aria-label="Drop the quote"
              title="Drop the quote"
              className="shrink-0 p-0.5 rounded text-surface-400 hover:text-surface-700 dark:hover:text-surface-200 hover:bg-surface-100 dark:hover:bg-surface-800"
            >
              <X size={12} aria-hidden />
            </ComposerPrimitive.QuoteDismiss>
          </div>
        </ComposerPrimitive.Quote>

        {attached.length > 0 && (
          <div className="flex gap-2 flex-wrap px-4 pt-3 border-t border-surface-200 dark:border-surface-800">
            {attached.map((image) => (
              <div key={image.path} className="relative group">
                {image.preview ? (
                  <img
                    src={image.preview}
                    alt={`Pasted, stored as ${image.path}`}
                    className="h-16 w-16 object-cover rounded-md border border-surface-300 dark:border-surface-700"
                  />
                ) : (
                  // The same square an image would occupy, so a mixed row lines
                  // up. The name is what identifies it, truncated rather than
                  // wrapped: a chip that grew to fit a long filename would push
                  // the others around.
                  <div
                    title={image.name}
                    className="h-16 w-16 flex flex-col items-center justify-center gap-1 p-1 rounded-md border border-surface-300 dark:border-surface-700 bg-surface-50 dark:bg-surface-800"
                  >
                    <FileText
                      size={20}
                      className="text-surface-500 dark:text-surface-400 shrink-0"
                      aria-hidden
                    />
                    <span className="w-full text-[10px] leading-tight text-center truncate text-surface-600 dark:text-surface-300">
                      {image.name}
                    </span>
                  </div>
                )}
                <button
                  type="button"
                  onClick={() => void removeAttachment(image)}
                  aria-label={`Remove ${image.path}`}
                  title="Remove, and delete the stored file"
                  className="absolute -top-1.5 -right-1.5 rounded-full bg-surface-800 dark:bg-surface-200 text-white dark:text-surface-900 p-0.5 opacity-90 hover:opacity-100"
                >
                  <X size={12} aria-hidden />
                </button>
              </div>
            ))}
          </div>
        )}

        {/* Wraps the composer rather than sitting inside it: the root is a
            provider that watches what is typed, so the input has to be within
            it. Draws nothing until a `/` is typed, and nothing at all when the
            agent has no skills. */}
        <SkillMenu
          commands={skills}
          onInvoke={invoke}
          actions={
            sessionId
              ? [
                  {
                    id: 'compact',
                    label: 'Compact',
                    description: 'Summarize conversation to reduce context usage.',
                    run: () => void compactSession(sessionId),
                  },
                ]
              : []
          }
        >
        {/* The skill this message invokes, beside what is typed rather than
            in it. */}
        {invoked && (
          <div
            className={`flex px-4 pt-3 ${attached.length > 0 ? '' : 'border-t border-surface-200 dark:border-surface-800'}`}
          >
            <SkillChip skill={invoked} tone="draft" onRemove={dropSkill} />
          </div>
        )}
        <ComposerPrimitive.Root
          onSubmit={sendSkillAlone}
          onDragOver={onDragOver}
          onDragLeave={onDragLeave}
          onDrop={onDrop}
          className={`flex gap-2 p-4 ${attached.length > 0 || invoked ? '' : 'border-t border-surface-200 dark:border-surface-800'}${
            // An outline round the whole box rather than a full-pane overlay:
            // the drop lands here, and saying so where it lands is less startling
            // than covering the conversation to say it.
            dragging ? ' ring-2 ring-inset ring-brand-500 rounded-md' : ''
          }`}
        >
          <ComposerPrimitive.Input
            ref={input}
            autoFocus
            disabled={disabled}
            // Handled here rather than by the composer's own attachment path,
            // which this project does not use: an image is stored as a session
            // file and named by path, not carried along with the message.
            addAttachmentOnPaste={false}
            onPaste={onPaste}
            // Backspace in an empty box takes the skill back, as it would a
            // character: the chip sits just before what is typed.
            onKeyDown={(e) => {
              if (e.key === 'Backspace' && invoked && textEmpty) dropSkill()
            }}
            // Nothing for a reader who may not send: the box is disabled, which
            // says so on its own, and a placeholder explaining why is an
            // explanation nobody asked for in the place they would have typed.
            // The Read-only badge beside the sessions carries the reason once.
            placeholder={
              pasting
                ? 'Storing the image…'
                : readOnly
                  ? undefined
                  : disabled
                    ? 'Start a session first'
                    : 'Message the agent…'
            }
            className="flex-1 px-3 py-2 rounded-md border border-surface-300 dark:border-surface-700 bg-white dark:bg-surface-800 focus:outline-none focus:ring-2 focus:ring-brand-500/40 focus:border-brand-500 text-surface-900 dark:text-surface-100 resize-none disabled:opacity-50"
          />
          {dictation && (
            <>
              {/* The browser's speech recognition, on where the workspace
                  allows it. Two buttons sharing one square, as send and stop
                  do, chosen by whether it is listening. */}
              <ComposerPrimitive.If dictation={false}>
                <ComposerPrimitive.Dictate
                  aria-label="Dictate"
                  title="Dictate"
                  disabled={disabled}
                  className="flex items-center px-3 py-2 rounded-md border border-surface-300 dark:border-surface-600 text-surface-600 dark:text-surface-300 hover:bg-surface-50 dark:hover:bg-surface-700 disabled:opacity-50"
                >
                  <Mic size={16} aria-hidden />
                </ComposerPrimitive.Dictate>
              </ComposerPrimitive.If>
              <ComposerPrimitive.If dictation>
                <ComposerPrimitive.StopDictation
                  aria-label="Stop dictating"
                  title="Stop dictating"
                  className="flex items-center px-3 py-2 rounded-md border border-red-300 dark:border-red-800 text-red-600 dark:text-red-400 bg-red-50 dark:bg-red-950/40 animate-pulse"
                >
                  <Mic size={16} aria-hidden />
                </ComposerPrimitive.StopDictation>
              </ComposerPrimitive.If>
            </>
          )}
          {/* One square of screen, two jobs, chosen by what is in the box
              rather than by the run state alone. An empty composer mid-reply
              has nothing to send, so it offers the stop; anything typed or
              pasted is worth sending even mid-reply, because a message sent
              then steers the turn at its next round boundary rather than
              waiting for a runtime. Send is what that person is reaching for,
              and clearing the box brings the stop back. */}
          {showSend && invoked && textEmpty ? (
            // The composer's own button stays disabled with no text, so a
            // skill picked alone is sent by the form -- see `sendSkillAlone`.
            <button
              type="submit"
              aria-label="Send"
              disabled={disabled}
              className="flex items-center gap-2 px-4 py-2 rounded-md bg-brand-700 hover:bg-brand-600 dark:bg-brand-600 dark:hover:bg-brand-500 text-white text-sm font-medium disabled:opacity-50"
            >
              <Send size={16} />
            </button>
          ) : showSend ? (
            <ComposerPrimitive.Send
              // Named, because the icon is the only thing in it and this square
              // changes which button it is: somebody listening rather than
              // looking is told what it became.
              aria-label="Send"
              disabled={disabled || composerEmpty}
              className="flex items-center gap-2 px-4 py-2 rounded-md bg-brand-700 hover:bg-brand-600 dark:bg-brand-600 dark:hover:bg-brand-500 text-white text-sm font-medium disabled:opacity-50"
            >
              <Send size={16} />
            </ComposerPrimitive.Send>
          ) : (
            <ComposerPrimitive.Cancel
              aria-label={stopping ? 'Stopping' : 'Stop'}
              disabled={stopping}
              title={
                stopping
                  ? 'Stopping at the end of the current step'
                  : 'Stop this reply'
              }
              className="flex items-center gap-2 px-4 py-2 rounded-md border border-surface-300 dark:border-surface-600 bg-white dark:bg-surface-700 text-surface-700 dark:text-surface-100 text-sm font-medium hover:bg-surface-50 dark:hover:bg-surface-600 disabled:opacity-60"
            >
              {/* The square is the universal "stop", and it keeps spinning while
                  the request is in flight: the turn ends at its next step, not the
                  instant the button is pressed, and a control that went still
                  immediately would promise something the system cannot do. */}
              {stopping ? <Loader size={16} className="animate-spin" /> : <Square size={16} />}
            </ComposerPrimitive.Cancel>
          )}
        </ComposerPrimitive.Root>
        </SkillMenu>
        {dictation && <DictationFailure />}
      </ThreadPrimitive.Root>
    </NewSessionHref.Provider>
  )
}

/** Why the last dictation ended, when it ended on an error. Without it a
 *  blocked microphone looks like a button that does nothing: the pulsing
 *  stop turns back into the microphone and the box stays empty. Gone when
 *  the next attempt starts. */
function DictationFailure() {
  const failure = useAuiState((s) => dictationFailure(s.composer.lastDictationEnd))
  if (!failure) return null
  return (
    <p role="status" className="mt-1 px-1 text-xs text-surface-600 dark:text-surface-400">
      {failure}
    </p>
  )
}
