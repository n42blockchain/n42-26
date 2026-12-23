# devlog-302: `/n42/h2/4` carries only the Decide

**Problem.** A participant published every H2 message twice: bare on the chain's own topic (`hotstuff_consensus`) and in an envelope on `/n42/h2/4`, which was
the topic of the migration. Every participant reads the first one, and a validator gets the message by the direct stream as well. The second copy costs
bandwidth, a place in the send queues and another look at each message.

**Change.** On `/n42/h2/4` only the Decide is published. Followers without a key, that act on Decides, may still listen there. Other kinds were only counted there.
Receiving is as before, on both topics and for all kinds: older members still send them. The observer's per-kind counters of that topic stay at zero for other kinds.

**Alternative.** Dropping the topic: followers that listen on nothing else would stop.

**Test.** `only_a_decide_goes_out_on_the_shared_topic_too`.
