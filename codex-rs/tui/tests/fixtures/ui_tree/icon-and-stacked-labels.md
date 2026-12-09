# Input

```json
{
  "type": "row",
  "props": {"gap": 2},
  "children": [
    {"type": "icon", "props": {"name": "info"}},
    {
      "type": "col",
      "props": {"gap": 0},
      "children": [
        {"type": "text", "children": ["Top aligned"]},
        {"type": "text", "children": ["With larger item gap"]}
      ]
    }
  ]
}
```

# Render(25,3) @ bd87792a5f9897d7a1eb675a87365abccd31b2172b027fdf2cf067b7d30a9b87

```
ⓘ  Top aligned
   With larger item gap
```

# Render(23,3) exact-fit @ 29ce1b915be95bab9c3741f4ba9e0839eb8a9a62cd866f335e12a2b76c1c6017

```
ⓘ  Top aligned
   With larger item gap
```

# Render(22,4) one-short @ cfe681eabb1dbea6eca2db8a97814e09cb8c53582d1ca6998b65f775f65fb0fa

```
ⓘ  Top aligned
   With larger item
   gap
```
