# Tweets

What was learned while building OM with AI. A day can have several tweets, or none.

For the bot that posts them:

1. Read `https://raw.githubusercontent.com/puneetvyas/OM/tweets/feed.json`. It lists every tweet, newest first.
2. Choose the oldest tweet whose `id` you have not posted. If there is none, post nothing.
3. Post `text` exactly as it is, attach the picture at `image_url`, and set its description to `image_alt`.
4. Remember the `id`, so that it is never posted twice.

`latest.json` holds only the newest tweet.
