import { render, screen } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { describe, expect, it, vi } from 'vitest'

import AgentActivity from './AgentActivity'

vi.mock('../lib/session', () => ({
  useSession: () => ({
    status: 'authenticated',
    session: { authorities: ['sessions:read', 'agents:read'] },
  }),
}))

vi.mock('../lib/chat', () => ({
  listAgents: vi.fn(async () => [{ id: 'a1', name: 'Front desk', enabled: true }]),
  agentActivity: vi.fn(async () => [
    { agent_id: 'a1', running: 0, queued: 0, waiting: 2, last_active_at: null, live_session_id: null },
  ]),
}))

describe('the agents at work', () => {
  // A parked turn may be held by a token cap or a sleep, not only an approval.
  it('calls a held agent paused, whatever holds it', async () => {
    const { container } = render(
      <MemoryRouter>
        <AgentActivity />
      </MemoryRouter>,
    )
    expect(await screen.findByText(/1 paused/)).toBeInTheDocument()
    expect(container.innerHTML).not.toMatch(/approval/)
  })
})
