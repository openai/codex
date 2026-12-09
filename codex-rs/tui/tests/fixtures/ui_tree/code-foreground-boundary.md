# Input

```json
{
  "type": "text",
  "props": {"color": "#B04A00"},
  "children": [
    "Run ",
    {"type": "code", "children": ["npm ", {"type": "text", "children": ["test"]}]},
    {"type": "text", "children": [" locally"]}
  ]
}
```

# Render(21,2) @ 7be0310362471afce9c0b237c81b8fb895eb543570767a364ab6e649c13ca13d

```
Run npm test locally
```

## Styles

```
[
  {"at":[0,0],"text":"Run ","fg":"#b04a00"},
  {"at":[4,0],"text":"npm test","fg":"#63a8f8","bg":"#333333"},
  {"at":[12,0],"text":" locally","fg":"#b04a00"}
]
```

# Render(12,3) at-code-boundary @ c8f176d2c27f32033e4b651b9be3b101cc4c7a373e7c47df70d2de377b16ad45

```
Run npm test
locally
```

## Styles

```
[
  {"at":[0,0],"text":"Run ","fg":"#b04a00"},
  {"at":[4,0],"text":"npm test","fg":"#63a8f8","bg":"#333333"},
  {"at":[0,1],"text":"locally","fg":"#b04a00"}
]
```

# Render(11,3) below-code-boundary @ 4d1cc5f2c075b5c8f2ce172df1f383c1a56e2469154cc4db2e2640de633be069

```
Run npm
test
locally
```

## Styles

```
[
  {"at":[0,0],"text":"Run ","fg":"#b04a00"},
  {"at":[4,0],"text":"npm ","fg":"#63a8f8","bg":"#333333"},
  {"at":[0,1],"text":"test","fg":"#63a8f8","bg":"#333333"},
  {"at":[0,2],"text":"locally","fg":"#b04a00"}
]
```
