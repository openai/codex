# Input

```json
{
  "type": "row",
  "props": {"gap": 1},
  "children": [
    {"type": "text", "props": {"maxLines": 1}, "children": ["abcdefgh"]},
    {"type": "badge", "props": {"color": "success"}, "children": ["ok"]}
  ]
}
```

# Render(13,1) @ c0a80a798dae026b2d8849113c5fd6a597ed6cd673455459a66f7c1e5d27381a

```
abcdefgh  ok
```

## Styles

```
[
  {"at":[9,0],"text":" ok ","fg":"green"}
]
```

# Render(12,1) one-short @ 1a1b82946f6a84c40151e6163867c770ff4fcf10c5c46d04c6c4ec6145034b95

```
abcdef…  ok
```

## Styles

```
[
  {"at":[8,0],"text":" ok ","fg":"green"}
]
```

# Render(6,1) badge-and-ellipsis @ a3eccd98f0b60c891732541db535a448d6f777e51e950fa7bba4eedf81e5f919

```
…  ok
```

## Styles

```
[
  {"at":[2,0],"text":" ok ","fg":"green"}
]
```
