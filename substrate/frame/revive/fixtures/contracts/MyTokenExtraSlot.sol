// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "@openzeppelin/contracts/token/ERC20/ERC20.sol";

/// An ERC20 whose `transfer` writes one storage slot more than a standard ERC20: a transfer to a
/// new holder creates two slots instead of one.
contract MyTokenExtraSlot is ERC20 {
    mapping(address => address) private lastSender;

    constructor(uint256 total) ERC20("TestToken1", "TT1") {
        // We mint `total` tokens to the creator of this contract, as
        // a sort of genesis.
        _mint(msg.sender, total);
    }

    function transfer(address to, uint256 value) public override returns (bool) {
        _transfer(msg.sender, to, value);
        lastSender[to] = msg.sender;
        return true;
    }
}
