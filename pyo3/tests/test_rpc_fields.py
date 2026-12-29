from chia_wallet_sdk import ProofOfSpace, PublicKey, SecretKey


def test_optional_pool_public_key():
    challenge = bytes(32)
    key = SecretKey.from_seed(challenge).public_key()

    def proof(pool_key):
        return ProofOfSpace(challenge, pool_key, None, key, 0, 0, 0, 0, 32, b"")

    assert proof(None).pool_public_key is None
    space = proof(key)
    original = space.clone()
    space.pool_public_key = PublicKey.infinity()
    assert space.pool_public_key.is_infinity()
    space.pool_public_key = None
    assert space.pool_public_key is None
    assert original.pool_public_key.to_bytes() == key.to_bytes()
