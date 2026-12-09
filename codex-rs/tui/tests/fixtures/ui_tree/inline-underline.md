# Input

```json
{
  "type": "text",
  "children": [
    "This sentence has ",
    {"type": "underline", "children": ["underlined"]},
    " text."
  ]
}
```

# Render(34,2) @ 26907543f486d4e4259ffb2f65eff3b7ae29f61c4d675415c662080c51732490

```
This sentence has underlined text.
```

## Styles

```
[
  {"at":[18,0],"text":"underlined","modifiers":["UNDERLINED"]}
]
```

# Render(28,3) at-word-boundary @ 08b088b189210be4af52bc78c9b223ffee6badea38d53d2b34d6538085bdaf66

```
This sentence has underlined
text.
```

## Styles

```
[
  {"at":[18,0],"text":"underlined","modifiers":["UNDERLINED"]}
]
```

# Render(27,3) below-word-boundary @ e6c3f534bbd714fb4e81168d11a960242aa8da1464d464c3db7444261816ee66

```
This sentence has
underlined text.
```

## Styles

```
[
  {"at":[0,1],"text":"underlined","modifiers":["UNDERLINED"]}
]
```
