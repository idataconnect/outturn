import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'

import ActionQueue from './ActionQueue'
import { answerApproval, type ActionItem } from '../lib/actions'

vi.mock('../lib/actions', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../lib/actions')>()),
  answerApproval: vi.fn(async () => ({ resumed: 1 })),
}))

const answer = vi.mocked(answerApproval)

/** A v7 id minted at a known instant, so the age phrase is deterministic. */
function idAt(millis: number): string {
  const hex = millis.toString(16).padStart(12, '0')
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-7000-8000-000000000000`
}

const NOW = Date.UTC(2026, 8, 26, 12, 0, 0)

function item(over: Partial<ActionItem> = {}): ActionItem {
  return {
    id: idAt(NOW - 5 * 60_000),
    workspace_id: 'w1',
    kind: 'approval.charge',
    event_id: null,
    payload: { question: 'Refund order 8812?' },
    state: 'pending',
    created_at: '2026-09-26T11:55:00Z',
    expires_at: null,
    ...over,
  }
}

describe('an empty queue', () => {
  it('says nothing is waiting rather than rendering an empty list', () => {
    render(<ActionQueue items={[]} now={NOW} />)
    expect(screen.getByText('Nothing is waiting on you.')).toBeInTheDocument()
    expect(screen.queryByRole('list')).not.toBeInTheDocument()
  })

  it('takes a caller-supplied quiet line', () => {
    render(<ActionQueue items={[]} quiet="All caught up." now={NOW} />)
    expect(screen.getByText('All caught up.')).toBeInTheDocument()
  })
})

/// A yes to a follow-up sends a held request again -- for one whose outcome is
/// not known, possibly a second charge -- so none is answered in bulk.
describe('follow-ups', () => {
  beforeEach(() => answer.mockClear())

  const followUp = (n: number, followup: string) =>
    item({
      id: idAt(NOW - n * 60_000),
      payload: { followup, reason: `charge ${n} did not go` },
    })

  it('are left out of Approve all', () => {
    render(
      <ActionQueue
        items={[followUp(1, 'unknown'), followUp(2, 'unknown'), followUp(3, 'unsent')]}
        now={NOW}
      />,
    )
    expect(screen.queryByRole('button', { name: /Approve/ })).not.toBeInTheDocument()
  })

  it('do not swell a group of ordinary approvals', () => {
    render(
      <ActionQueue
        items={[
          item({ id: idAt(NOW - 60_000) }),
          item({ id: idAt(NOW - 120_000) }),
          followUp(3, 'unknown'),
        ]}
        now={NOW}
      />,
    )
    expect(screen.getByRole('button', { name: 'Approve all 2' })).toBeInTheDocument()
  })

  it('say what became of the request', () => {
    render(<ActionQueue items={[followUp(1, 'unknown'), followUp(2, 'unsent')]} now={NOW} />)
    expect(screen.getByText('Charge: sent, outcome not known')).toBeInTheDocument()
    expect(screen.getByText('Charge: approved, not sent')).toBeInTheDocument()
    expect(screen.queryByText('Charge to approve')).not.toBeInTheDocument()
  })
})

describe('a waiting item', () => {
  it('names what it is and what it is about', () => {
    render(<ActionQueue items={[item()]} now={NOW} />)
    expect(screen.getByText('Charge to approve')).toBeInTheDocument()
    expect(screen.getByText(/Refund order 8812\?/)).toBeInTheDocument()
  })

  it('says how long it has been waiting rather than when it arrived', () => {
    // "waiting 5 minutes", not "5 minutes ago": the reader is being told how
    // long it has been nobody's answer.
    render(<ActionQueue items={[item()]} now={NOW} />)
    expect(screen.getByText(/waiting 5 minutes/)).toBeInTheDocument()
    expect(screen.queryByText(/ago/)).not.toBeInTheDocument()
  })

  it('renders a kind nobody wrote a label for', () => {
    // A new producer must not be a blank row.
    render(<ActionQueue items={[item({ kind: 'approval.budget_override' })]} now={NOW} />)
    expect(screen.getByText('Budget override')).toBeInTheDocument()
  })

  it('shows no summary when the payload has no line worth showing', () => {
    render(<ActionQueue items={[item({ payload: {} })]} now={NOW} />)
    expect(screen.getByText('Charge to approve')).toBeInTheDocument()
  })

  it('ignores a payload field of the wrong type', () => {
    // `payload` is free-form jsonb from a producer this component does not
    // know, and `[object Object]` on a row is worse than no summary.
    render(<ActionQueue items={[item({ payload: { question: { nested: true } } })]} now={NOW} />)
    expect(screen.queryByText(/object/i)).not.toBeInTheDocument()
  })
})

describe('which workspace a row belongs to', () => {
  it('is not shown when every row is from the same one', () => {
    // The column would be the same word repeated.
    render(
      <ActionQueue
        items={[item(), item({ id: idAt(NOW - 60_000) })]}
        workspaceNames={{ w1: 'Acme' }}
        now={NOW}
      />,
    )
    expect(screen.queryByText(/in Acme/)).not.toBeInTheDocument()
  })

  it('is shown once the queue spans more than one', () => {
    render(
      <ActionQueue
        items={[item(), item({ id: idAt(NOW - 60_000), workspace_id: 'w2' })]}
        workspaceNames={{ w1: 'Acme', w2: 'Kestrel' }}
        now={NOW}
      />,
    )
    expect(screen.getByText('in Acme')).toBeInTheDocument()
    expect(screen.getByText('in Kestrel')).toBeInTheDocument()
  })

  it('falls back to part of the id when no name was given', () => {
    render(
      <ActionQueue
        items={[item({ workspace_id: 'abcdef1234' }), item({ workspace_id: 'w2' })]}
        now={NOW}
      />,
    )
    expect(screen.getByText('in abcdef12')).toBeInTheDocument()
  })
})

describe('expiry', () => {
  it('is not shown while it is far off', () => {
    // An expiry a week out is noise on every row.
    const far = new Date(NOW + 7 * 86_400_000).toISOString()
    render(<ActionQueue items={[item({ expires_at: far })]} now={NOW} />)
    expect(screen.queryByText(/expires/)).not.toBeInTheDocument()
  })

  it('is shown once it is close enough to change what to do next', () => {
    const soon = new Date(NOW + 10 * 60_000).toISOString()
    render(<ActionQueue items={[item({ expires_at: soon })]} now={NOW} />)
    expect(screen.getByText(/expires in 10 mins/)).toBeInTheDocument()
  })

  it('says so when it has already passed', () => {
    const gone = new Date(NOW - 60_000).toISOString()
    render(<ActionQueue items={[item({ expires_at: gone })]} now={NOW} />)
    expect(screen.getByText('expired')).toBeInTheDocument()
  })
})

describe('opening an item', () => {
  it('offers no affordance when there is nowhere to go', () => {
    // A row that looks clickable and is not is worse than one that never
    // offered.
    render(<ActionQueue items={[item()]} now={NOW} />)
    expect(screen.queryByRole('button')).not.toBeInTheDocument()
  })

  it('opens on a click when a handler was given', async () => {
    const onOpen = vi.fn()
    render(<ActionQueue items={[item()]} onOpen={onOpen} now={NOW} />)
    await userEvent.click(screen.getByRole('button'))
    expect(onOpen).toHaveBeenCalledTimes(1)
    expect(onOpen.mock.calls[0][0].kind).toBe('approval.charge')
  })

  it('opens from the keyboard, since a div with a button role gets nothing free', async () => {
    const onOpen = vi.fn()
    render(<ActionQueue items={[item()]} onOpen={onOpen} now={NOW} />)
    const row = screen.getByRole('button')
    row.focus()
    await userEvent.keyboard('{Enter}')
    expect(onOpen).toHaveBeenCalledTimes(1)
    await userEvent.keyboard(' ')
    expect(onOpen).toHaveBeenCalledTimes(2)
  })
})

describe('something that has only just arrived', () => {
  it('reads as part of the sentence, not as a heading', () => {
    // "Just now" stands alone; after "waiting" it is lower case.
    render(<ActionQueue items={[item({ id: idAt(NOW) })]} now={NOW} />)
    expect(screen.getByText(/waiting just now/)).toBeInTheDocument()
  })
})

describe('approving several of one kind together', () => {
  const two = () => [
    item({ id: idAt(NOW - 120_000), payload: { question: 'Charge bk_1 780 pence?' } }),
    item({ id: idAt(NOW - 60_000), payload: { question: 'Charge bk_2 120 pence?' } }),
  ]

  beforeEach(() => answer.mockClear())

  it('is not offered for a single item', () => {
    render(<ActionQueue items={[item()]} now={NOW} />)
    expect(screen.queryByRole('button', { name: /approve all/i })).not.toBeInTheDocument()
  })

  it('is not offered across different kinds', () => {
    render(
      <ActionQueue
        items={[item(), item({ id: idAt(NOW - 1000), kind: 'approval.refund' })]}
        now={NOW}
      />,
    )
    expect(screen.queryByRole('button', { name: /approve all/i })).not.toBeInTheDocument()
  })

  it('lists every item it covers beside the control', () => {
    render(<ActionQueue items={two()} now={NOW} />)
    const group = screen.getByRole('region', { name: /approve all/i })
    expect(group).toHaveTextContent('Charge bk_1 780 pence?')
    expect(group).toHaveTextContent('Charge bk_2 120 pence?')
    expect(screen.getByRole('button', { name: 'Approve all 2' })).toBeInTheDocument()
  })

  it('answers each item with a plain approval and nothing wider', async () => {
    const items = two()
    const onAnswered = vi.fn()
    render(<ActionQueue items={items} onAnswered={onAnswered} now={NOW} />)
    await userEvent.click(screen.getByRole('button', { name: 'Approve all 2' }))
    expect(answer).toHaveBeenCalledTimes(2)
    expect(answer).toHaveBeenCalledWith(items[0].id, { approved: true, requests: 1 })
    expect(answer).toHaveBeenCalledWith(items[1].id, { approved: true, requests: 1 })
    expect(onAnswered).toHaveBeenCalled()
  })

  it('lists and counts every request of an approval that covers several', async () => {
    const charge = (path: string, pounds: number) => ({
      method: 'POST',
      host: 'pay.example.com',
      path,
      money: {
        amount: pounds * 100,
        currency: 'GBP',
        minor_units: 2,
        display: `£${pounds}.00`,
        figure: String(pounds),
        field: 'amount_pence',
      },
    })
    const items = [
      item({
        id: idAt(NOW - 120_000),
        payload: { ...charge('/a', 30), also: [charge('/b', 400)] },
      }),
      item({ id: idAt(NOW - 60_000), payload: charge('/c', 20) }),
    ]
    render(<ActionQueue items={items} now={NOW} />)
    const group = screen.getByRole('region', { name: /approve all/i })
    expect(group).toHaveTextContent('£30.00 · POST /a on pay.example.com')
    expect(group).toHaveTextContent('£400.00 · POST /b on pay.example.com')
    // The row does not show the first amount as if it were the whole.
    expect(screen.getAllByText('£30.00', { exact: false })).toHaveLength(1)
    expect(screen.getByText(/— 2 requests/)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Approve all 3' }))
    expect(answer).toHaveBeenCalledWith(items[0].id, { approved: true, requests: 2 })
    expect(answer).toHaveBeenCalledWith(items[1].id, { approved: true, requests: 1 })
  })

  it('shows a failure against its item and leaves that one pending', async () => {
    const items = two()
    answer.mockRejectedValueOnce(new Error('the network went away'))
    render(<ActionQueue items={items} now={NOW} />)
    await userEvent.click(screen.getByRole('button', { name: 'Approve all 2' }))

    expect(await screen.findByRole('alert')).toHaveTextContent(/network went away/i)
    // The second still went through; only the failed one is offered again.
    expect(answer).toHaveBeenCalledTimes(2)
    const group = screen.getByRole('region', { name: /approve all/i })
    expect(group).toHaveTextContent('Charge bk_1 780 pence?')
    expect(group).not.toHaveTextContent('Charge bk_2 120 pence?')
  })
})

describe('a row with an amount', () => {
  const money = { amount: 4000, currency: 'GBP', minor_units: 2, display: '£40.00', figure: '40', field: 'amount_pence' }

  it('says the amount as money, and the risk it worked out to', () => {
    render(
      <ActionQueue items={[item({ payload: { question: 'Charge bk_1?', risk: 'medium', money } })]} now={NOW} />,
    )
    expect(screen.getByText('£40.00')).toBeInTheDocument()
    expect(screen.getByText('Medium risk')).toBeInTheDocument()
  })

  it('says neither where the payload carries neither', () => {
    render(<ActionQueue items={[item()]} now={NOW} />)
    expect(screen.queryByText(/ risk$/)).toBeNull()
  })

  it('puts the amount beside each item an Approve all answers', () => {
    const items = [
      item({ id: idAt(NOW - 60_000), payload: { question: 'Charge bk_1?', money } }),
      item({
        id: idAt(NOW - 30_000),
        payload: { question: 'Charge bk_2?', money: { ...money, amount: 999, display: '£9.99' } },
      }),
    ]
    render(<ActionQueue items={items} now={NOW} />)
    const group = screen.getByRole('region', { name: /approve all/i })
    expect(group).toHaveTextContent('£40.00 · Charge bk_1?')
    expect(group).toHaveTextContent('£9.99 · Charge bk_2?')
  })
})
