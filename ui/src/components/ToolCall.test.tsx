import type { ToolCallMessagePartProps } from '@assistant-ui/react'
import { render, screen } from '@testing-library/react'
import { describe, expect, it } from 'vitest'

import ToolCall from './ToolCall'
import { heldRequest } from '../lib/held'

function call(args: Record<string, unknown>) {
  const props = { toolName: 'fetch_url', args } as unknown as ToolCallMessagePartProps
  return render(<ToolCall {...props} />)
}

describe('a call held for approval', () => {
  it('reads as waiting, not as an error', () => {
    // Held is reported as an error to the model, which must not retry it,
    // but to a person it is a question somebody has not answered yet.
    const { container } = call({
      action: 'Charging the card',
      details: 'this needs approval before it can go out',
      isError: true,
      gated: true,
    })
    expect(screen.getByRole('img', { name: 'Waiting for approval' })).toBeInTheDocument()
    expect(screen.getByText('Waiting for approval')).toBeInTheDocument()
    expect(container.firstElementChild).toHaveAttribute('data-state', 'gated')
  })

  it('names the request and never shows the refusal written for the model', () => {
    call({
      details: JSON.stringify({
        Error:
          'this needs approval before it can go out: POST /charges on pay.example.com requires "charge". Somebody has been asked to approve it',
        method: 'POST',
        url: 'https://pay.example.com/charges',
      }),
      isError: true,
      gated: true,
    })
    expect(screen.getByText('POST /charges on pay.example.com')).toBeInTheDocument()
    expect(screen.queryByText(/error/i)).toBeNull()
    expect(screen.queryByText(/needs approval before/)).toBeNull()
  })

  it('says who approved it once somebody has', () => {
    const { container } = call({
      details: 'this needs approval before it can go out',
      isError: true,
      gated: true,
      answer: { approved: true, by: 'Dana Reyes' },
    })
    expect(screen.getByRole('img', { name: 'Approved' })).toBeInTheDocument()
    expect(screen.getByText(/Approved by Dana Reyes/)).toBeInTheDocument()
    expect(screen.queryByRole('img', { name: 'Waiting for approval' })).toBeNull()
    expect(container.firstElementChild).toHaveAttribute('data-state', 'approved')
  })

  it('says who declined it', () => {
    const { container } = call({
      details: 'this needs approval before it can go out',
      isError: true,
      gated: true,
      answer: { approved: false, by: 'Dana Reyes' },
    })
    expect(screen.getByText(/Declined by Dana Reyes/)).toBeInTheDocument()
    expect(container.firstElementChild).toHaveAttribute('data-state', 'declined')
  })

  it('still reads as an error when it really failed', () => {
    const { container } = call({ details: 'connection refused', isError: true })
    expect(screen.queryByRole('img', { name: 'Waiting for approval' })).toBeNull()
    expect(container.firstElementChild).toHaveAttribute('data-state', 'error')
  })
})

describe('the request a held call was', () => {
  it('is read from the fields a skill tool echoes', () => {
    expect(
      heldRequest(
        JSON.stringify({ Error: 'x', method: 'post', url: 'http://hollowbrook:8084/charges?x=1' }),
      ),
    ).toBe('POST /charges on hollowbrook')
  })

  it('is read from the sentence a fetch returns, decoded', () => {
    expect(
      heldRequest(
        JSON.stringify({
          error:
            "this needs approval before it can go out: PUT /v4/values/%272026%20(new)%27!D6 on sheets.example.com requires \"write\".",
        }),
      ),
    ).toBe("PUT /v4/values/'2026 (new)'!D6 on sheets.example.com")
  })

  it('is nothing where neither is there', () => {
    expect(heldRequest('held')).toBeNull()
  })
})
