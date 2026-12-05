def approve_refund(amount_cents, user_role, already_refunded=False):
    if already_refunded:
        return False
    return True
