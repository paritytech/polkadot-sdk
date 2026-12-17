// SPDX-License-Identifier: MIT
pragma solidity ^0.8.24;

/**
 * @title FrameMemory
 * @dev Fixture for the tests of the memory that the frames of a call stack hold.
 */
contract FrameMemory {
    /// Whether `callRepeatedly` ran to its end, and how many of its calls succeeded then.
    bool public finished;
    uint32 public succeeded;
    /// The number of `growMemory` calls that ran to their end.
    uint32 public grown;

    /// Grows the memory of this frame to `memorySize` bytes, then calls itself, one frame
    /// below the other, until `callsLeft` is 0. Returns the number of frames that ran, this
    /// one included. A frame whose call fails counts itself only.
    function recurse(uint32 callsLeft, uint64 memorySize) external returns (uint32 frames) {
        if (memorySize > 0) {
            assembly {
                mstore8(sub(memorySize, 1), 0xff)
            }
        }
        if (callsLeft == 0) {
            return 1;
        }
        (bool success, bytes memory output) = address(this).call(
            abi.encodeCall(this.recurse, (callsLeft - 1, memorySize))
        );
        if (!success) {
            return 1;
        }
        return abi.decode(output, (uint32)) + 1;
    }

    /// Grows the memory of this frame to each of `memorySizes` bytes, one after the other,
    /// then calls itself, one frame below the other, until `callsLeft` is 0. Returns the
    /// number of frames that ran, this one included. A frame whose call fails counts itself
    /// only.
    function recurseGrowing(
        uint32 callsLeft,
        uint64[3] calldata memorySizes
    ) external returns (uint32 frames) {
        for (uint256 i = 0; i < memorySizes.length; i++) {
            uint64 memorySize = memorySizes[i];
            assembly {
                mstore8(sub(memorySize, 1), 0xff)
            }
        }
        if (callsLeft == 0) {
            return 1;
        }
        (bool success, bytes memory output) = address(this).call(
            abi.encodeCall(this.recurseGrowing, (callsLeft - 1, memorySizes))
        );
        if (!success) {
            return 1;
        }
        return abi.decode(output, (uint32)) + 1;
    }

    /// Grows the memory of this frame to `memorySize` bytes and counts that it did.
    function growMemory(uint64 memorySize) external {
        assembly {
            mstore8(sub(memorySize, 1), 0xff)
        }
        grown += 1;
    }

    /// Calls `first` and then `second` without input, `rounds` times, one call after the
    /// other. Returns how many of the calls to each of them succeeded.
    function callInTurn(
        address first,
        address second,
        uint32 rounds
    ) external returns (uint32 firstCount, uint32 secondCount) {
        for (uint32 i = 0; i < rounds; i++) {
            (bool success, ) = first.call("");
            if (success) {
                firstCount++;
            }
            (success, ) = second.call("");
            if (success) {
                secondCount++;
            }
        }
    }

    /// Calls `target` without input `calls` times, one call after the other, and records
    /// how many of the calls succeeded.
    function callRepeatedly(address target, uint32 calls) external returns (uint32 count) {
        for (uint32 i = 0; i < calls; i++) {
            (bool success, ) = target.call("");
            if (success) {
                count++;
            }
        }
        finished = true;
        succeeded = count;
    }
}
